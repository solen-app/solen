//! 按数据类型复用的契约数据视图组件（`storage` 与 `generic`）。
//!
//! 遵循 `plugin-contracts.md` 第 2.2 节：App 对每种数据只实现一份渲染组件；
//! 「位置」功能区舞台与 `⌘K` 统一浮层只是不同的外壳，挂载并复用本模块的同一套状态与渲染逻辑。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, Entity, FontWeight, InteractiveElement as _, IntoElement as _,
    MouseButton, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, div, px,
};
use solen_app::plugin::{
    AttrKey, ContractDownloadItem, GenericFilter, GenericFilterKind, GenericHeader, GenericItem,
    GenericItemOpen, GenericPage, GenericSelectMode, GenericView, ImageAspect, StorageEntry,
    StorageListOutput, StorageRoot, StorageRootKind,
};
use solen_app::{
    BulkDownloadSource, PlaceAccountListEntry, PlaceDownloadItem, PlaceIconKind, PlaceTargetKind,
};

use super::attr::{
    attr_column_label, compact_date, extract_attr_size, file_ext_badge, format_attr_value,
    format_duration_secs, render_seeders_health, storage_root_kind_label, summarize_header_attrs,
};
use super::image_cache::{render_artwork, render_glyph};
use super::{AccountGenericListReq, DirectSingleReq, PlacesState, StorageDirNav};
use crate::widgets::{
    self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, KEY_RADIUS, Kind, Size, Toward,
};
use crate::{format, theme};

/// 组件当前挂载的外壳形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatasetHost {
    /// 「位置」原生功能区主舞台
    PlacesStage,
    /// `⌘K` 统一浮层内的首层容器预览
    CmdKPreview,
}

/// 存储源目录的展示视图模式（16:9 缩略图画廊 / 紧凑列表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageViewMode {
    Grid,
    List,
}

/// `storage` 文件列表排序字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageSortField {
    Name,
    Size,
    Mtime,
}

impl StorageSortField {
    pub fn next(self) -> Self {
        match self {
            StorageSortField::Name => StorageSortField::Mtime,
            StorageSortField::Mtime => StorageSortField::Size,
            StorageSortField::Size => StorageSortField::Name,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            StorageSortField::Name => tr!("名称", "名稱", "Name"),
            StorageSortField::Size => tr!("大小", "大小", "Size"),
            StorageSortField::Mtime => tr!("修改时间", "修改時間", "Modified"),
        }
    }
}

/// 面包屑中的单个可回退节点。
#[derive(Debug, Clone)]
pub enum BreadcrumbTarget {
    /// 回到当前账户的 `storage.roots` 列表
    AccountRoots,
    /// 回到 `storage` 指定路径
    StoragePath {
        root: String,
        root_name: String,
        root_kind: StorageRootKind,
        path: String,
    },
    /// 回到 `generic` 指定 target
    GenericTarget { target: String, history_len: usize },
    /// 回到单插件专属页的上一次 `generic.search` 搜索结果
    PluginSearch {
        query: String,
        filters: BTreeMap<String, serde_json::Value>,
    },
}

/// 可执行键盘回车或上下移动的目标行动作。
#[derive(Debug, Clone)]
pub enum FocusedRowAction {
    OpenStorageRoot(StorageRoot),
    EnterStorageDir {
        root: String,
        root_name: String,
        root_kind: StorageRootKind,
        path: String,
    },
    DownloadSingle {
        plugin_id: Option<String>,
        account_id: Option<String>,
        item: PlaceDownloadItem,
        display_name: String,
        size: Option<u64>,
    },
    OpenGenericTarget {
        target: String,
        crumb_label: String,
    },
}

/// 当前打开的数据视图载荷。
#[derive(Debug, Clone)]
pub enum DatasetBody {
    Loading {
        title: String,
    },
    Error {
        title: String,
        message: String,
        account_required: bool,
    },
    StorageRoots {
        roots: Vec<StorageRoot>,
        kind_filter: Option<StorageRootKind>,
    },
    StorageFolder {
        root: String,
        root_name: String,
        root_kind: StorageRootKind,
        /// 当该账户拥有多个 roots 时为 true，允许从面包屑首段退回 roots 列表
        has_multiple_roots: bool,
        path: String,
        entries: Vec<StorageEntry>,
        next_cursor: Option<String>,
        loading_more: bool,
        sort_field: StorageSortField,
        sort_asc: bool,
        view_mode: StorageViewMode,
        checked_paths: BTreeSet<String>,
        last_checked: Option<String>,
    },
    Generic {
        target: String,
        /// `generic.list` 当前选中的结构化页签、筛选与排序状态（保持 `target` 本身不透明）
        list_query: solen_app::plugin::GenericListQuery,
        /// 若该页面来自 `generic.search`，记录当时的 `(query, filters)` 以支持游标翻页与筛选器更新
        search_origin: Option<(String, BTreeMap<String, serde_json::Value>)>,
        /// 若该页面是从单插件 `generic.search` 结果下钻打开的子页，继承源搜索 `(query, filters)` 供首段面包屑安全退回
        parent_search: Option<(String, BTreeMap<String, serde_json::Value>)>,
        /// 当插件未返回 `page.path` 时由宿主维护的层级面包屑 `(标题, target)`
        history: Vec<(String, String)>,
        page: Box<GenericPage>,
        next_cursor: Option<String>,
        loading_more: bool,
        collapsed_sections: BTreeSet<usize>,
        checked_ids: BTreeSet<String>,
        last_checked: Option<String>,
    },
    DownloadBatch {
        title: String,
        subtitle: Option<String>,
        items: Vec<ContractDownloadItem>,
        checked_indices: BTreeSet<usize>,
        last_checked: Option<usize>,
    },
}

/// 一份完整的契约数据视图状态（可在 `⌘K` 浮层与「位置」功能区之间直接零拷贝移交）。
#[derive(Debug, Clone)]
pub struct DatasetState {
    pub request_seq: u64,
    pub plugin_id: String,
    pub plugin_name: String,
    pub account_id: Option<String>,
    pub account_label: Option<String>,
    /// 账户关联的 `generic.lists` 快捷页签（从账户行打开时提供切换）
    pub account_lists: Vec<PlaceAccountListEntry>,
    pub active_list_id: Option<String>,
    /// 当前目录 / 当前页的本地即时过滤词
    pub filter_query: String,
    /// 键盘上下焦点所在的可交互行下标
    pub focused_row: usize,
    /// 用户为当前视图显式指定的保存目录（`None` 时走应用默认保存目录）
    pub custom_folder: Option<PathBuf>,
    /// 是否由外部粘贴的链接打开
    pub from_pasted_url: Option<String>,
    /// 该粘贴目标是否为非账户级目标（在位置中打开时应记入无账号 `recent_place`）
    pub is_non_account_paste: bool,
    pub body: DatasetBody,
}

/// 构造 `DatasetState` 的公共来源标识。
#[derive(Debug, Clone)]
pub struct DatasetOrigin {
    pub request_seq: u64,
    pub plugin_id: String,
    pub plugin_name: String,
    pub account_id: Option<String>,
    pub account_label: Option<String>,
}

/// 构造 `DatasetBody::StorageFolder` 的目录上下文。
#[derive(Debug, Clone)]
pub struct StorageFolderInit {
    pub root: String,
    pub root_name: String,
    pub root_kind: StorageRootKind,
    pub has_multiple_roots: bool,
    pub path: String,
}

/// 位置视图可固定到「常用」或记入「最近打开」的定位描述。
#[derive(Debug, Clone)]
pub struct PinDescriptor {
    pub target_kind: PlaceTargetKind,
    pub root: Option<String>,
    pub path_or_target: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub icon_kind: PlaceIconKind,
}

impl DatasetState {
    pub fn new_loading(origin: DatasetOrigin, title: String) -> Self {
        Self {
            request_seq: origin.request_seq,
            plugin_id: origin.plugin_id,
            plugin_name: origin.plugin_name,
            account_id: origin.account_id,
            account_label: origin.account_label,
            account_lists: Vec::new(),
            active_list_id: None,
            filter_query: String::new(),
            focused_row: 0,
            custom_folder: None,
            from_pasted_url: None,
            is_non_account_paste: false,
            body: DatasetBody::Loading { title },
        }
    }

    pub fn from_storage_output(
        origin: DatasetOrigin,
        folder: StorageFolderInit,
        out: StorageListOutput,
    ) -> Self {
        let has_media_visuals = out.entries.iter().any(|e| {
            !e.dir
                && (e.thumb.is_some()
                    || e.mime
                        .as_deref()
                        .is_some_and(|m| m.starts_with("video/") || m.starts_with("image/")))
        });
        Self {
            request_seq: origin.request_seq,
            plugin_id: origin.plugin_id,
            plugin_name: origin.plugin_name,
            account_id: origin.account_id,
            account_label: origin.account_label,
            account_lists: Vec::new(),
            active_list_id: None,
            filter_query: String::new(),
            focused_row: 0,
            custom_folder: None,
            from_pasted_url: None,
            is_non_account_paste: false,
            body: DatasetBody::StorageFolder {
                root: folder.root,
                root_name: folder.root_name,
                root_kind: folder.root_kind,
                has_multiple_roots: folder.has_multiple_roots,
                path: folder.path,
                entries: out.entries,
                next_cursor: out.next,
                loading_more: false,
                sort_field: StorageSortField::Name,
                sort_asc: true,
                view_mode: if has_media_visuals {
                    StorageViewMode::Grid
                } else {
                    StorageViewMode::List
                },
                checked_paths: BTreeSet::new(),
                last_checked: None,
            },
        }
    }

    pub fn from_generic_page(
        origin: DatasetOrigin,
        target: String,
        history: Vec<(String, String)>,
        page: GenericPage,
    ) -> Self {
        let mut collapsed_sections = BTreeSet::new();
        let mut checked_ids = BTreeSet::new();
        for (s_idx, sec) in page.sections.iter().enumerate() {
            if sec.collapsed {
                collapsed_sections.insert(s_idx);
            }
            for item in &sec.items {
                if item.preselect && matches!(item.open, GenericItemOpen::Download { .. }) {
                    checked_ids.insert(item.id.clone());
                }
            }
        }
        let next_cursor = page.next_cursor.clone();
        Self {
            request_seq: origin.request_seq,
            plugin_id: origin.plugin_id,
            plugin_name: origin.plugin_name,
            account_id: origin.account_id,
            account_label: origin.account_label,
            account_lists: Vec::new(),
            active_list_id: None,
            filter_query: String::new(),
            focused_row: 0,
            custom_folder: None,
            from_pasted_url: None,
            is_non_account_paste: false,
            body: DatasetBody::Generic {
                target,
                list_query: solen_app::plugin::GenericListQuery::default(),
                search_origin: None,
                parent_search: None,
                history,
                page: Box::new(page),
                next_cursor,
                loading_more: false,
                collapsed_sections,
                checked_ids,
                last_checked: None,
            },
        }
    }

    pub fn from_generic_search_page(
        origin: DatasetOrigin,
        query: String,
        filters: BTreeMap<String, serde_json::Value>,
        page: GenericPage,
    ) -> Self {
        let mut ds = Self::from_generic_page(origin, String::new(), Vec::new(), page);
        if let DatasetBody::Generic { search_origin, .. } = &mut ds.body {
            *search_origin = Some((query, filters));
        }
        ds
    }

    pub fn from_download_batch(
        origin: DatasetOrigin,
        title: String,
        subtitle: Option<String>,
        items: Vec<ContractDownloadItem>,
    ) -> Self {
        let checked_indices: BTreeSet<usize> = (0..items.len()).collect();
        Self {
            request_seq: origin.request_seq,
            plugin_id: origin.plugin_id,
            plugin_name: origin.plugin_name,
            account_id: origin.account_id,
            account_label: origin.account_label,
            account_lists: Vec::new(),
            active_list_id: None,
            filter_query: String::new(),
            focused_row: 0,
            custom_folder: None,
            from_pasted_url: None,
            is_non_account_paste: false,
            body: DatasetBody::DownloadBatch {
                title,
                subtitle,
                items,
                checked_indices,
                last_checked: None,
            },
        }
    }

    /// 当前位置若支持固定到「常用」或记入「最近打开」，返回其定位参数。
    pub fn pin_descriptor(&self) -> Option<PinDescriptor> {
        match &self.body {
            DatasetBody::StorageFolder {
                root,
                root_name,
                root_kind,
                path,
                ..
            } => {
                let trimmed = path.trim_matches('/');
                let title = if trimmed.is_empty() {
                    root_name.clone()
                } else {
                    trimmed
                        .rsplit_once('/')
                        .map_or_else(|| trimmed.to_owned(), |(_, leaf)| leaf.to_owned())
                };
                let subtitle = Some(
                    self.account_label
                        .clone()
                        .unwrap_or_else(|| self.plugin_name.clone()),
                );
                let icon_kind = match root_kind {
                    StorageRootKind::Folder => PlaceIconKind::Folder,
                    StorageRootKind::Chat => PlaceIconKind::Chat,
                    StorageRootKind::Group => PlaceIconKind::Group,
                    StorageRootKind::Topic => PlaceIconKind::Topic,
                };
                Some(PinDescriptor {
                    target_kind: PlaceTargetKind::Storage,
                    root: Some(root.clone()),
                    path_or_target: path.clone(),
                    title,
                    subtitle,
                    icon_kind,
                })
            }
            DatasetBody::Generic {
                target,
                search_origin,
                page,
                ..
            } => {
                if search_origin.is_some() || target.trim().is_empty() {
                    return None;
                }
                let title = page
                    .header
                    .as_ref()
                    .map(|h| h.title.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| page.title.clone());
                let subtitle = Some(self.plugin_name.clone());
                let icon_kind = if target.contains('/') || target.starts_with("repo:") {
                    PlaceIconKind::Repo
                } else {
                    PlaceIconKind::List
                };
                Some(PinDescriptor {
                    target_kind: PlaceTargetKind::Generic,
                    root: None,
                    path_or_target: target.clone(),
                    title,
                    subtitle,
                    icon_kind,
                })
            }
            _ => None,
        }
    }

    /// 当前视图若支持第三档「整体下载」（下载此文件夹 / 下载筛选结果），返回对应的 `(按钮文案, BulkDownloadSource)`。
    pub fn bulk_download_action(&self) -> Option<(String, BulkDownloadSource)> {
        match &self.body {
            DatasetBody::StorageFolder {
                root,
                root_kind,
                path,
                entries,
                ..
            } => {
                if entries.is_empty() {
                    return None;
                }
                let count = entries.len();
                let label = match root_kind {
                    StorageRootKind::Chat | StorageRootKind::Group | StorageRootKind::Topic => {
                        tr_format!(
                            "下载当前频道 · {count}+ 项",
                            "下載目前頻道 · {count}+ 項",
                            "Download channel · {count}+"
                        )
                    }
                    StorageRootKind::Folder => tr_format!(
                        "下载此文件夹 · {count} 项",
                        "下載此資料夾 · {count} 項",
                        "Download folder · {count}"
                    ),
                };
                Some((
                    label,
                    BulkDownloadSource::StorageFolder {
                        plugin_id: self.plugin_id.clone(),
                        account_id: self.account_id.clone(),
                        root: root.clone(),
                        path: path.clone(),
                    },
                ))
            }
            DatasetBody::Generic {
                target,
                list_query,
                search_origin,
                page,
                ..
            } => {
                let downloadable_count: usize = page
                    .sections
                    .iter()
                    .flat_map(|s| s.items.iter())
                    .filter(|item| {
                        matches!(item.open, GenericItemOpen::Download { url: Some(_), .. })
                    })
                    .count();
                if downloadable_count == 0 {
                    return None;
                }
                let label = tr_format!(
                    "下载全部文件 · {downloadable_count}{}",
                    "下載全部檔案 · {downloadable_count}{}",
                    "Download all · {downloadable_count}{}",
                    if page.next_cursor.is_some() { "+" } else { "" }
                );
                let src = if let Some((q, filters)) = search_origin {
                    BulkDownloadSource::GenericSearch {
                        plugin_id: self.plugin_id.clone(),
                        account_id: self.account_id.clone(),
                        q: q.clone(),
                        filters: filters.clone(),
                    }
                } else {
                    BulkDownloadSource::GenericTarget {
                        plugin_id: self.plugin_id.clone(),
                        account_id: self.account_id.clone(),
                        target: target.clone(),
                        query: list_query.clone(),
                    }
                };
                Some((label, src))
            }
            _ => None,
        }
    }

    /// 汇总当前所有已勾选的待下载项、选中数与已知合计字节数。
    pub fn selected_downloads(&self) -> (Vec<PlaceDownloadItem>, usize, u64) {
        let mut items = Vec::new();
        let mut total_bytes = 0u64;
        match &self.body {
            DatasetBody::StorageFolder {
                root,
                entries,
                checked_paths,
                ..
            } => {
                for entry in entries {
                    if !entry.dir && checked_paths.contains(&entry.path) {
                        if let Some(sz) = entry.size {
                            total_bytes = total_bytes.saturating_add(sz);
                        }
                        items.push(PlaceDownloadItem::StorageFile {
                            root: root.clone(),
                            path: entry.path.clone(),
                            name: entry.name.clone(),
                        });
                    }
                }
            }
            DatasetBody::Generic {
                page, checked_ids, ..
            } => {
                for sec in &page.sections {
                    for item in &sec.items {
                        if checked_ids.contains(&item.id)
                            && let Some(dl) = generic_item_to_download(item)
                        {
                            if let Some(sz) = extract_attr_size(&item.attrs) {
                                total_bytes = total_bytes.saturating_add(sz);
                            }
                            items.push(dl);
                        }
                    }
                }
            }
            DatasetBody::DownloadBatch {
                items: batch_items,
                checked_indices,
                ..
            } => {
                for (idx, item) in batch_items.iter().enumerate() {
                    if checked_indices.contains(&idx) {
                        if let Some(sz) = item.size {
                            total_bytes = total_bytes.saturating_add(sz);
                        }
                        items.push(PlaceDownloadItem::Direct {
                            title: item.title.clone(),
                            url: item.url.clone(),
                            headers: item.headers.clone(),
                            expected_checksum: item.expected_checksum.clone(),
                        });
                    }
                }
            }
            _ => {}
        }
        let count = items.len();
        (items, count, total_bytes)
    }

    /// 全选或取消全选当前过滤条件下的全部可下载条目。
    pub fn toggle_select_all_visible(&mut self) {
        let q = self.filter_query.trim().to_ascii_lowercase();
        match &mut self.body {
            DatasetBody::StorageFolder {
                entries,
                checked_paths,
                ..
            } => {
                let visible_files: Vec<String> = entries
                    .iter()
                    .filter(|e| {
                        !e.dir && (q.is_empty() || e.name.to_ascii_lowercase().contains(&q))
                    })
                    .map(|e| e.path.clone())
                    .collect();
                if visible_files.is_empty() {
                    return;
                }
                let all_checked = visible_files.iter().all(|p| checked_paths.contains(p));
                if all_checked {
                    for p in &visible_files {
                        checked_paths.remove(p);
                    }
                } else {
                    for p in visible_files {
                        checked_paths.insert(p);
                    }
                }
            }
            DatasetBody::Generic {
                page,
                collapsed_sections,
                checked_ids,
                ..
            } => {
                let visible_ids: Vec<String> = page
                    .sections
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| !collapsed_sections.contains(idx))
                    .flat_map(|(_, sec)| sec.items.iter())
                    .filter(|item| {
                        generic_item_to_download(item).is_some()
                            && (q.is_empty()
                                || item.title.to_ascii_lowercase().contains(&q)
                                || item
                                    .subtitle
                                    .as_deref()
                                    .is_some_and(|s| s.to_ascii_lowercase().contains(&q)))
                    })
                    .map(|item| item.id.clone())
                    .collect();
                if visible_ids.is_empty() {
                    return;
                }
                let all_checked = visible_ids.iter().all(|id| checked_ids.contains(id));
                if all_checked {
                    for id in &visible_ids {
                        checked_ids.remove(id);
                    }
                } else {
                    for id in visible_ids {
                        checked_ids.insert(id);
                    }
                }
            }
            DatasetBody::DownloadBatch {
                items,
                checked_indices,
                ..
            } => {
                let visible: Vec<usize> = items
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| {
                        q.is_empty()
                            || item
                                .title
                                .as_deref()
                                .unwrap_or(&item.url)
                                .to_ascii_lowercase()
                                .contains(&q)
                    })
                    .map(|(idx, _)| idx)
                    .collect();
                if visible.is_empty() {
                    return;
                }
                let all_checked = visible.iter().all(|idx| checked_indices.contains(idx));
                if all_checked {
                    for idx in &visible {
                        checked_indices.remove(idx);
                    }
                } else {
                    for idx in visible {
                        checked_indices.insert(idx);
                    }
                }
            }
            _ => {}
        }
    }

    /// 键盘上下移动当前视图焦点行，并返回焦点行总数。
    pub fn step_focus(&mut self, down: bool) -> bool {
        let count = self.interactive_actions().len();
        if count == 0 {
            self.focused_row = 0;
            return false;
        }
        let clamped = self.focused_row.min(count - 1);
        self.focused_row = if down {
            (clamped + 1).min(count - 1)
        } else {
            clamped.saturating_sub(1)
        };
        true
    }

    /// 获取当前键盘聚焦行的主操作。
    pub fn current_focused_action(&self) -> Option<FocusedRowAction> {
        let actions = self.interactive_actions();
        if actions.is_empty() {
            return None;
        }
        let idx = self.focused_row.min(actions.len() - 1);
        actions.into_iter().nth(idx)
    }

    fn interactive_actions(&self) -> Vec<FocusedRowAction> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        match &self.body {
            DatasetBody::StorageRoots { roots, kind_filter } => roots
                .iter()
                .filter(|r| {
                    kind_filter.is_none_or(|k| r.kind == k)
                        && (q.is_empty() || r.name.to_ascii_lowercase().contains(&q))
                })
                .cloned()
                .map(FocusedRowAction::OpenStorageRoot)
                .collect(),
            DatasetBody::StorageFolder {
                root,
                root_name,
                root_kind,
                entries,
                sort_field,
                sort_asc,
                ..
            } => {
                let sorted = sorted_storage_entries(entries, &q, *sort_field, *sort_asc);
                sorted
                    .into_iter()
                    .map(|entry| {
                        if entry.dir {
                            FocusedRowAction::EnterStorageDir {
                                root: root.clone(),
                                root_name: root_name.clone(),
                                root_kind: *root_kind,
                                path: entry.path.clone(),
                            }
                        } else {
                            FocusedRowAction::DownloadSingle {
                                plugin_id: Some(self.plugin_id.clone()),
                                account_id: self.account_id.clone(),
                                item: PlaceDownloadItem::StorageFile {
                                    root: root.clone(),
                                    path: entry.path.clone(),
                                    name: entry.name.clone(),
                                },
                                display_name: entry.name.clone(),
                                size: entry.size,
                            }
                        }
                    })
                    .collect()
            }
            DatasetBody::Generic {
                page,
                collapsed_sections,
                ..
            } => {
                let mut out = Vec::new();
                for (s_idx, sec) in page.sections.iter().enumerate() {
                    if collapsed_sections.contains(&s_idx) {
                        continue;
                    }
                    for item in &sec.items {
                        if !q.is_empty()
                            && !item.title.to_ascii_lowercase().contains(&q)
                            && !item
                                .subtitle
                                .as_deref()
                                .is_some_and(|s| s.to_ascii_lowercase().contains(&q))
                        {
                            continue;
                        }
                        match &item.open {
                            GenericItemOpen::Page { target }
                            | GenericItemOpen::Expand { target } => {
                                out.push(FocusedRowAction::OpenGenericTarget {
                                    target: target.clone(),
                                    crumb_label: item.title.clone(),
                                });
                            }
                            GenericItemOpen::Download { .. } => {
                                if let Some(dl) = generic_item_to_download(item) {
                                    out.push(FocusedRowAction::DownloadSingle {
                                        plugin_id: Some(self.plugin_id.clone()),
                                        account_id: self.account_id.clone(),
                                        item: dl,
                                        display_name: item.title.clone(),
                                        size: extract_attr_size(&item.attrs),
                                    });
                                }
                            }
                        }
                    }
                }
                out
            }
            DatasetBody::DownloadBatch { items, .. } => items
                .iter()
                .filter(|item| {
                    q.is_empty()
                        || item
                            .title
                            .as_deref()
                            .unwrap_or(&item.url)
                            .to_ascii_lowercase()
                            .contains(&q)
                })
                .map(|item| {
                    let display_name = item.title.clone().unwrap_or_else(|| item.url.clone());
                    FocusedRowAction::DownloadSingle {
                        plugin_id: Some(self.plugin_id.clone()),
                        account_id: self.account_id.clone(),
                        item: PlaceDownloadItem::Direct {
                            title: item.title.clone(),
                            url: item.url.clone(),
                            headers: item.headers.clone(),
                            expected_checksum: item.expected_checksum.clone(),
                        },
                        display_name,
                        size: item.size,
                    }
                })
                .collect(),
            DatasetBody::Loading { .. } | DatasetBody::Error { .. } => Vec::new(),
        }
    }
}

pub fn generic_item_to_download(item: &GenericItem) -> Option<PlaceDownloadItem> {
    match &item.open {
        GenericItemOpen::Download {
            url: Some(raw_url),
            headers,
            expected_checksum,
        } => Some(PlaceDownloadItem::Direct {
            title: Some(item.title.clone()),
            url: raw_url.clone(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            expected_checksum: expected_checksum.clone(),
        }),
        GenericItemOpen::Download { url: None, .. }
            if item.id.starts_with("http://") || item.id.starts_with("https://") =>
        {
            Some(PlaceDownloadItem::Direct {
                title: Some(item.title.clone()),
                url: item.id.clone(),
                headers: Vec::new(),
                expected_checksum: None,
            })
        }
        _ => None,
    }
}

pub fn sorted_storage_entries<'a>(
    entries: &'a [StorageEntry],
    lower_query: &str,
    sort_field: StorageSortField,
    sort_asc: bool,
) -> Vec<&'a StorageEntry> {
    let mut filtered: Vec<&'a StorageEntry> = entries
        .iter()
        .filter(|entry| {
            lower_query.is_empty() || entry.name.to_ascii_lowercase().contains(lower_query)
        })
        .collect();
    filtered.sort_by(|a, b| {
        // 文件夹始终排在文件之前，符合桌面文件浏览器直觉
        match (a.dir, b.dir) {
            (true, false) => return std::cmp::Ordering::Less,
            (false, true) => return std::cmp::Ordering::Greater,
            _ => {}
        }
        let ord = match sort_field {
            StorageSortField::Name => a
                .name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.name.cmp(&b.name)),
            StorageSortField::Size => a
                .size
                .unwrap_or(0)
                .cmp(&b.size.unwrap_or(0))
                .then_with(|| a.name.cmp(&b.name)),
            StorageSortField::Mtime => a
                .mtime
                .as_deref()
                .unwrap_or("")
                .cmp(b.mtime.as_deref().unwrap_or(""))
                .then_with(|| a.name.cmp(&b.name)),
        };
        if sort_asc { ord } else { ord.reverse() }
    });
    filtered
}

/// 渲染 `16×16` 统一勾选框（对齐设计稿 `.chk`）。
pub fn render_checkbox(checked: bool) -> Div {
    let base = div()
        .w(px(16.))
        .h(px(16.))
        .rounded(px(5.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center();
    if checked {
        base.bg(theme::accent())
            .border_1()
            .border_color(theme::accent())
            .text_color(theme::on())
            .child(Icon::new(IconName::Check).size(px(11.)))
    } else {
        base.bg(theme::sunken())
            .border_1()
            .border_color(theme::outline())
    }
}

/// 渲染徽章微标（对齐设计稿 `.ub`）。
pub fn render_badge(text: impl Into<SharedString>, accent_tone: bool) -> Div {
    let d = div()
        .px(px(6.))
        .py(px(2.))
        .rounded(px(6.))
        .flex_none()
        .text_size(px(10.8))
        .font_weight(FontWeight::MEDIUM)
        .border_1();
    if accent_tone {
        d.border_color(theme::alpha(theme::accent(), 0.45))
            .bg(theme::alpha(theme::accent(), 0.13))
            .text_color(theme::accent())
    } else {
        d.border_color(theme::rule())
            .bg(theme::wash())
            .text_color(theme::ink_2())
    }
    .child(text.into())
}

impl PlacesState {
    /// 渲染按数据类型复用的主体区域（同时支持 `PlacesStage` 与 `CmdKPreview` 两种外壳）。
    pub(super) fn render_dataset_surface(
        &mut self,
        host: DatasetHost,
        narrow: bool,
        filter_input: &Entity<InputState>,
        done_names: &BTreeSet<String>,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(ds) = self.dataset_for(host).cloned() else {
            return div();
        };

        let mut container = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(12.));

        // 账户含多个 generic.lists 时（如 GitHub 星标/仓库、Hugging Face 模型/数据集），在舞台顶部展示列表页签
        if host == DatasetHost::PlacesStage && ds.account_lists.len() > 1 {
            let pid = ds.plugin_id.clone();
            let pname = ds.plugin_name.clone();
            let acc_id = ds.account_id.clone();
            let acc_lbl = ds.account_label.clone();
            let all_lists = ds.account_lists.clone();
            let active_list = ds.active_list_id.clone();
            container = container.child(div().flex_none().flex().flex_wrap().gap(px(6.)).children(
                ds.account_lists.iter().map(|entry| {
                    let list_id = entry.id.clone();
                    let label = crate::i18n::plugin(&entry.title, &entry.title_i18n).to_owned();
                    let on = active_list.as_deref() == Some(list_id.as_str());
                    let pid = pid.clone();
                    let pname = pname.clone();
                    let acc_id = acc_id.clone();
                    let acc_lbl = acc_lbl.clone();
                    let lists_clone = all_lists.clone();
                    widgets::chip(
                        SharedString::from(format!("acct-list-tab-{pid}-{list_id}")),
                        label,
                        on,
                        Toward::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.open_account_generic_list(
                                AccountGenericListReq {
                                    plugin_id: pid.clone(),
                                    plugin_name: pname.clone(),
                                    account_id: acc_id.clone(),
                                    account_label: acc_lbl.clone(),
                                    lists: lists_clone.clone(),
                                    list_id: list_id.clone(),
                                },
                                window,
                                cx,
                            );
                        }),
                    )
                    .h(px(28.))
                    .px(px(11.))
                    .text_size(px(12.))
                }),
            ));
        }

        match &ds.body {
            DatasetBody::Loading { title } => container.child(
                div()
                    .flex_1()
                    .min_h(px(180.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(8.))
                    .text_size(px(13.))
                    .text_color(theme::ink_3())
                    .child(tr_format!(
                        "正在加载 {title}…",
                        "正在載入 {title}…",
                        "Loading {title}…"
                    )),
            ),
            DatasetBody::Error {
                title,
                message,
                account_required,
            } => {
                let pid = ds.plugin_id.clone();
                let is_auth = *account_required;
                container.child(
                    div()
                        .p(px(18.))
                        .rounded(px(CONTAINER_RADIUS))
                        .border_1()
                        .border_color(theme::alpha(theme::warn(), 0.40))
                        .bg(theme::alpha(theme::warn(), 0.07))
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::warn())
                                .child(if is_auth {
                                    tr_format!(
                                        "访问 {title} 需要登录账号",
                                        "存取 {title} 需要登入帳號",
                                        "Sign in required to access {title}"
                                    )
                                } else {
                                    tr_format!(
                                        "无法打开 {title}",
                                        "無法開啟 {title}",
                                        "Could not open {title}"
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(12.5))
                                .line_height(px(19.))
                                .text_color(theme::ink_2())
                                .child(message.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .when(
                                    is_auth
                                        || (ds.account_id.is_none()
                                            && self.plugin_supports_login(&pid, cx)),
                                    |row| {
                                        let pid_login = pid.clone();
                                        row.child(
                                            Button::new(
                                                SharedString::from(format!(
                                                    "dataset-err-login-{host:?}"
                                                )),
                                                if host == DatasetHost::CmdKPreview {
                                                    tr!(
                                                        "在浏览中登录 →",
                                                        "在瀏覽中登入 →",
                                                        "Sign in in Browse →"
                                                    )
                                                } else {
                                                    tr!("登录账号", "登入帳號", "Sign in")
                                                },
                                                if is_auth {
                                                    Kind::Primary
                                                } else {
                                                    Kind::Secondary
                                                },
                                            )
                                            .size(Size::Small)
                                            .on_click(
                                                cx.listener(move |this, _, window, cx| {
                                                    this.open_plugin_and_start_login(
                                                        pid_login.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        )
                                    },
                                )
                                .child(
                                    Button::new(
                                        SharedString::from(format!("dataset-err-retry-{host:?}")),
                                        tr!("重试", "重試", "Retry"),
                                        Kind::Secondary,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(
                                        move |this, _, window, cx| {
                                            this.reload_dataset(host, window, cx);
                                        },
                                    )),
                                ),
                        ),
                )
            }
            DatasetBody::StorageRoots { roots, kind_filter } => self.render_storage_roots_body(
                container,
                host,
                &ds,
                (roots, *kind_filter),
                filter_input,
                cx,
            ),
            DatasetBody::StorageFolder {
                root,
                root_name,
                root_kind,
                entries,
                next_cursor,
                loading_more,
                sort_field,
                sort_asc,
                view_mode,
                checked_paths,
                ..
            } => self.render_storage_folder_body(
                container,
                StorageFolderRenderCtx {
                    host,
                    narrow,
                    ds: &ds,
                    root,
                    root_name,
                    root_kind: *root_kind,
                    entries,
                    next_cursor: next_cursor.as_deref(),
                    loading_more: *loading_more,
                    sort_field: *sort_field,
                    sort_asc: *sort_asc,
                    view_mode: *view_mode,
                    checked_paths,
                    filter_input,
                    done_names,
                },
                cx,
            ),
            DatasetBody::Generic {
                page,
                next_cursor,
                loading_more,
                collapsed_sections,
                checked_ids,
                ..
            } => self.render_generic_page_body(
                container,
                GenericPageRenderCtx {
                    host,
                    narrow,
                    ds: &ds,
                    page,
                    next_cursor: next_cursor.as_deref(),
                    loading_more: *loading_more,
                    collapsed_sections,
                    checked_ids,
                    filter_input,
                    done_names,
                },
                cx,
            ),
            DatasetBody::DownloadBatch {
                title,
                subtitle,
                items,
                checked_indices,
                ..
            } => self.render_download_batch_body(
                container,
                DownloadBatchRenderCtx {
                    host,
                    narrow,
                    ds: &ds,
                    title,
                    subtitle: subtitle.as_deref(),
                    items,
                    checked_indices,
                },
                cx,
            ),
        }
    }

    fn render_storage_roots_body(
        &mut self,
        container: Div,
        host: DatasetHost,
        ds: &DatasetState,
        (roots, kind_filter): (&[StorageRoot], Option<StorageRootKind>),
        filter_input: &Entity<InputState>,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut counts: BTreeMap<u8, (StorageRootKind, usize)> = BTreeMap::new();
        for r in roots {
            let order = match r.kind {
                StorageRootKind::Folder => 0,
                StorageRootKind::Chat => 1,
                StorageRootKind::Group => 2,
                StorageRootKind::Topic => 3,
            };
            counts.entry(order).or_insert((r.kind, 0)).1 += 1;
        }
        let show_kind_chips = counts.len() > 1;

        let toolbar = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .when(show_kind_chips, |row| {
                row.child(filter_pill(
                    SharedString::from(format!("roots-kind-all-{host:?}")),
                    tr!("全部", "全部", "All"),
                    Some(roots.len() as u64),
                    kind_filter.is_none(),
                    cx.listener(move |this, _, _, cx| {
                        if let Some(d) = this.dataset_for_mut(host)
                            && let DatasetBody::StorageRoots {
                                kind_filter: kf, ..
                            } = &mut d.body
                        {
                            *kf = None;
                            d.focused_row = 0;
                            cx.notify();
                        }
                    }),
                ))
                .children(counts.values().map(|(kind, cnt)| {
                    let k = *kind;
                    let count = *cnt as u64;
                    filter_pill(
                        SharedString::from(format!("roots-kind-{}-{host:?}", k.as_str())),
                        storage_root_kind_label(k),
                        Some(count),
                        kind_filter == Some(k),
                        cx.listener(move |this, _, _, cx| {
                            if let Some(d) = this.dataset_for_mut(host)
                                && let DatasetBody::StorageRoots {
                                    kind_filter: kf, ..
                                } = &mut d.body
                            {
                                *kf = Some(k);
                                d.focused_row = 0;
                                cx.notify();
                            }
                        }),
                    )
                }))
            })
            .child(render_inline_filter_box(
                filter_input,
                !ds.filter_query.is_empty(),
                host,
                cx,
            ));

        let q = ds.filter_query.trim().to_ascii_lowercase();
        let filtered: Vec<&StorageRoot> = roots
            .iter()
            .filter(|r| {
                kind_filter.is_none_or(|k| r.kind == k)
                    && (q.is_empty() || r.name.to_ascii_lowercase().contains(&q))
            })
            .collect();

        let body: AnyElement = if filtered.is_empty() {
            render_empty_hint(tr!(
                "没有匹配的目录或对话",
                "沒有匹配的目錄或對話",
                "No matching folders or chats"
            ))
        } else {
            let pinned_keys: BTreeSet<(String, Option<String>, String)> = self
                .sidebar
                .pinned
                .iter()
                .filter(|p| {
                    p.target_kind == PlaceTargetKind::Storage
                        && p.path_or_target.trim_matches('/').is_empty()
                })
                .map(|p| {
                    (
                        p.plugin_id.clone(),
                        p.account_id.clone(),
                        p.root.clone().unwrap_or_default(),
                    )
                })
                .collect();

            div()
                .border_1()
                .border_color(theme::rule())
                .rounded(px(12.))
                .bg(theme::alpha(theme::ink(), 0.02))
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    div()
                        .min_h(px(30.))
                        .px(px(12.))
                        .bg(theme::sunken())
                        .border_b_1()
                        .border_color(theme::alpha(theme::ink(), 0.06))
                        .flex()
                        .items_center()
                        .gap(px(11.))
                        .text_size(px(11.5))
                        .text_color(theme::ink_3())
                        .child(div().w(px(34.)).flex_none())
                        .child(div().flex_1().child(tr!("名称", "名稱", "Name")))
                        .child(
                            div()
                                .w(px(90.))
                                .text_right()
                                .child(tr!("类型", "類型", "Kind")),
                        )
                        .child(div().w(px(110.)).flex_none()),
                )
                .children(filtered.iter().enumerate().map(|(idx, root_item)| {
                    let r_clone = (*root_item).clone();
                    let r_pin = (*root_item).clone();
                    let is_pinned = pinned_keys.contains(&(
                        ds.plugin_id.clone(),
                        ds.account_id.clone(),
                        root_item.id.clone(),
                    ));
                    let focused = idx == ds.focused_row;
                    let pid = ds.plugin_id.clone();
                    let pname = ds.plugin_name.clone();
                    let acc_id = ds.account_id.clone();
                    let acc_lbl = ds.account_label.clone();

                    div()
                        .id(SharedString::from(format!(
                            "storage-root-{host:?}-{}",
                            root_item.id
                        )))
                        .group("root-row")
                        .min_h(px(52.))
                        .px(px(12.))
                        .border_b_1()
                        .border_color(theme::alpha(theme::ink(), 0.05))
                        .when(focused, |row| row.bg(theme::alpha(theme::accent(), 0.09)))
                        .hover(|s| s.bg(theme::alpha(theme::ink(), 0.05)))
                        .flex()
                        .items_center()
                        .gap(px(11.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.enter_storage_root(host, r_clone.clone(), true, window, cx);
                        }))
                        .child(render_artwork(
                            None,
                            &root_item.id,
                            &root_item.name,
                            ImageAspect::Icon,
                            34.,
                            34.,
                            17.,
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::ink())
                                        .child(root_item.name.clone()),
                                )
                                .when(is_pinned, |t| {
                                    t.child(
                                        div()
                                            .flex_none()
                                            .text_size(px(11.5))
                                            .text_color(theme::accent())
                                            .child(tr!("已固定", "已釘選", "Pinned")),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .w(px(90.))
                                .flex_none()
                                .text_right()
                                .text_size(px(12.))
                                .text_color(theme::ink_3())
                                .child(storage_root_kind_label(root_item.kind)),
                        )
                        .child(
                            div()
                                .w(px(110.))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap(px(6.))
                                .when(!is_pinned, |act| {
                                    act.child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "pin-root-{host:?}-{}",
                                                root_item.id
                                            )))
                                            .invisible()
                                            .group_hover("root-row", |s| s.visible())
                                            .h(px(26.))
                                            .px(px(8.))
                                            .rounded(px(7.))
                                            .border_1()
                                            .border_color(theme::outline())
                                            .bg(theme::wash())
                                            .hover(|s| s.bg(theme::hover()))
                                            .flex()
                                            .items_center()
                                            .text_size(px(11.5))
                                            .text_color(theme::ink())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.pin_storage_root(
                                                    &pid,
                                                    &pname,
                                                    acc_id.as_deref(),
                                                    acc_lbl.as_deref(),
                                                    &r_pin,
                                                    cx,
                                                );
                                            }))
                                            .child(tr!("固定到常用", "釘選至常用", "Pin")),
                                    )
                                })
                                .child(
                                    Icon::new(IconName::ChevronRight)
                                        .size(px(14.))
                                        .text_color(theme::ink_3()),
                                ),
                        )
                }))
                .into_any_element()
        };

        container.child(toolbar).child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(body)
                .overflow_y_scrollbar()
                .id(SharedString::from(format!("roots-scroll-{host:?}"))),
        )
    }

    fn render_storage_folder_body(
        &mut self,
        container: Div,
        view: StorageFolderRenderCtx<'_>,
        cx: &mut Context<Self>,
    ) -> Div {
        let host = view.host;
        let narrow = view.narrow;
        let ds = view.ds;
        let filter_input = view.filter_input;
        let done_names = view.done_names;
        let sort_field = view.sort_field;
        let sort_asc = view.sort_asc;
        let view_mode = view.view_mode;
        let sort_arrow = if sort_asc { "↑" } else { "↓" };

        let view_toggle = div()
            .h(px(30.))
            .rounded(px(8.))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::wash())
            .overflow_hidden()
            .flex()
            .items_center()
            .child(
                div()
                    .id(SharedString::from(format!("storage-view-grid-{host:?}")))
                    .h_full()
                    .px(px(10.))
                    .bg(if view_mode == StorageViewMode::Grid {
                        theme::hover()
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .flex()
                    .items_center()
                    .text_size(px(12.))
                    .font_weight(if view_mode == StorageViewMode::Grid {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if view_mode == StorageViewMode::Grid {
                        theme::ink()
                    } else {
                        theme::ink_3()
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_storage_view_mode(host, StorageViewMode::Grid, cx);
                    }))
                    .child(tr!("画廊", "畫廊", "Gallery")),
            )
            .child(div().w(px(1.)).h(px(14.)).bg(theme::rule()))
            .child(
                div()
                    .id(SharedString::from(format!("storage-view-list-{host:?}")))
                    .h_full()
                    .px(px(10.))
                    .bg(if view_mode == StorageViewMode::List {
                        theme::hover()
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .flex()
                    .items_center()
                    .text_size(px(12.))
                    .font_weight(if view_mode == StorageViewMode::List {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if view_mode == StorageViewMode::List {
                        theme::ink()
                    } else {
                        theme::ink_3()
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_storage_view_mode(host, StorageViewMode::List, cx);
                    }))
                    .child(tr!("列表", "清單", "List")),
            );

        let toolbar = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(render_inline_filter_box(
                filter_input,
                !ds.filter_query.is_empty(),
                host,
                cx,
            ))
            .child(div().flex_1())
            .child(view_toggle)
            .child(
                div()
                    .id(SharedString::from(format!("storage-sort-field-{host:?}")))
                    .h(px(30.))
                    .px(px(10.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme::outline())
                    .bg(theme::wash())
                    .hover(|s| s.bg(theme::hover()))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .text_size(px(12.))
                    .text_color(theme::ink_2())
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(d) = this.dataset_for_mut(host)
                            && let DatasetBody::StorageFolder { sort_field: sf, .. } = &mut d.body
                        {
                            *sf = sf.next();
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .text_color(theme::ink_3())
                            .child(tr!("排序", "排序", "Sort")),
                    )
                    .child(div().text_color(theme::ink()).child(sort_field.label())),
            )
            .child(
                div()
                    .id(SharedString::from(format!("storage-sort-dir-{host:?}")))
                    .h(px(30.))
                    .px(px(9.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme::outline())
                    .bg(theme::wash())
                    .hover(|s| s.bg(theme::hover()))
                    .flex()
                    .items_center()
                    .text_size(px(12.))
                    .text_color(theme::ink_2())
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(d) = this.dataset_for_mut(host)
                            && let DatasetBody::StorageFolder { sort_asc: sa, .. } = &mut d.body
                        {
                            *sa = !*sa;
                            cx.notify();
                        }
                    }))
                    .child(sort_arrow),
            );

        let q = ds.filter_query.trim().to_ascii_lowercase();
        let sorted = sorted_storage_entries(view.entries, &q, sort_field, sort_asc);
        let ordered_file_paths: Vec<String> = sorted
            .iter()
            .filter(|e| !e.dir)
            .map(|e| e.path.clone())
            .collect();
        let show_duration_col = !narrow && sorted.iter().any(|e| e.duration.is_some());
        let show_res_col = !narrow && sorted.iter().any(|e| e.resolution.is_some());
        let show_mtime_col = !narrow && sorted.iter().any(|e| e.mtime.is_some());

        let list_el: AnyElement = if sorted.is_empty() {
            render_empty_hint(if q.is_empty() {
                tr!("此文件夹为空", "此資料夾為空", "This folder is empty")
            } else {
                tr!(
                    "当前目录中没有匹配项",
                    "目前目錄中沒有匹配項",
                    "No matching items in this folder"
                )
            })
        } else if view_mode == StorageViewMode::Grid {
            self.render_storage_media_grid(&view, &sorted, &ordered_file_paths, cx)
        } else {
            let mut rows_vec: Vec<AnyElement> = Vec::with_capacity(sorted.len());
            for (idx, entry) in sorted.iter().enumerate() {
                let checked = !entry.dir && view.checked_paths.contains(&entry.path);
                let focused = idx == ds.focused_row;
                let is_done = !entry.dir && done_names.contains(&entry.name);
                let thumb_img = entry.thumb.as_deref().and_then(|url| {
                    self.images.get_or_queue_for_plugin(
                        Some(&ds.plugin_id),
                        ds.account_id.as_deref(),
                        url,
                    )
                });

                let icon_cell: AnyElement = if entry.thumb.is_some() {
                    render_artwork(
                        thumb_img,
                        &entry.path,
                        &entry.name,
                        ImageAspect::Wide,
                        64.,
                        36.,
                        7.,
                    )
                    .into_any_element()
                } else if entry.dir {
                    div()
                        .w(px(30.))
                        .h(px(30.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(theme::rule())
                        .bg(theme::wash())
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme::ink_2())
                        .child(Icon::new(IconName::Folder).size(px(15.)))
                        .into_any_element()
                } else {
                    widgets::mono(div())
                        .w(px(30.))
                        .h(px(30.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(theme::rule())
                        .bg(theme::wash())
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(8.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::ink_2())
                        .child(file_ext_badge(&entry.name))
                        .into_any_element()
                };

                let entry_path_chk = entry.path.clone();
                let ordered_for_shift = ordered_file_paths.clone();
                let chk_cell: AnyElement = if entry.dir {
                    div().w(px(16.)).h(px(16.)).flex_none().into_any_element()
                } else {
                    div()
                        .id(SharedString::from(format!("chk-storage-{host:?}-{idx}")))
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(
                            cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                                cx.stop_propagation();
                                this.toggle_storage_check(
                                    host,
                                    &entry_path_chk,
                                    event.modifiers().shift,
                                    &ordered_for_shift,
                                    cx,
                                );
                            }),
                        )
                        .child(render_checkbox(checked))
                        .into_any_element()
                };

                let pid = ds.plugin_id.clone();
                let acc_id = ds.account_id.clone();
                let root_id = view.root.to_owned();
                let root_name = view.root_name.to_owned();
                let root_kind = view.root_kind;
                let entry_path = entry.path.clone();
                let entry_name = entry.name.clone();
                let entry_dir = entry.dir;
                let entry_size = entry.size;

                let hover_pid = pid.clone();
                let hover_acc = acc_id.clone();
                let hover_root = root_id.clone();
                let hover_path = entry_path.clone();
                let hover_name = entry_name.clone();

                let row_el = div()
                    .id(SharedString::from(format!("storage-row-{host:?}-{idx}")))
                    .group("st-row")
                    .min_h(px(if entry.thumb.is_some() { 54. } else { 46. }))
                    .px(px(12.))
                    .border_b_1()
                    .border_color(theme::alpha(theme::ink(), 0.06))
                    .when(checked || focused, |r| {
                        r.bg(theme::alpha(
                            theme::accent(),
                            if checked { 0.11 } else { 0.06 },
                        ))
                    })
                    .hover(|s| s.bg(theme::alpha(theme::ink(), 0.05)))
                    .flex()
                    .items_center()
                    .gap(px(11.))
                    .cursor_pointer()
                    .on_click(
                        cx.listener(move |this, event: &gpui_kit::ClickEvent, window, cx| {
                            if let Some(d) = this.dataset_for_mut(host) {
                                d.focused_row = idx;
                            }
                            if entry_dir {
                                this.navigate_storage_dir(
                                    host,
                                    StorageDirNav {
                                        root: root_id.clone(),
                                        root_name: root_name.clone(),
                                        root_kind,
                                        path: entry_path.clone(),
                                    },
                                    window,
                                    cx,
                                );
                            } else if event.click_count() >= 2 {
                                this.enqueue_direct_single(
                                    DirectSingleReq {
                                        plugin_id: Some(pid.clone()),
                                        account_id: acc_id.clone(),
                                        item: PlaceDownloadItem::StorageFile {
                                            root: root_id.clone(),
                                            path: entry_path.clone(),
                                            name: entry_name.clone(),
                                        },
                                        display_name: entry_name.clone(),
                                        size: entry_size,
                                        close_cmdk: host == DatasetHost::CmdKPreview,
                                    },
                                    window,
                                    cx,
                                );
                            } else {
                                cx.notify();
                            }
                        }),
                    )
                    .child(chk_cell)
                    .child(icon_cell)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(7.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if is_done {
                                                theme::ink_3()
                                            } else {
                                                theme::ink()
                                            })
                                            .child(entry.name.clone()),
                                    )
                                    .when_some(
                                        entry.resolution.as_ref().filter(|_| narrow),
                                        |t, res| t.child(render_badge(res.clone(), false)),
                                    ),
                            )
                            .when_some(
                                entry.mime.as_deref().filter(|m| !m.is_empty() && !narrow),
                                |col, mime| {
                                    col.child(
                                        div()
                                            .truncate()
                                            .text_size(px(11.5))
                                            .text_color(theme::ink_3())
                                            .child(mime.to_owned()),
                                    )
                                },
                            ),
                    )
                    .when(show_duration_col, |r| {
                        r.child(
                            widgets::mono(div())
                                .w(px(72.))
                                .flex_none()
                                .text_right()
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .child(
                                    entry.duration.map(format_duration_secs).unwrap_or_default(),
                                ),
                        )
                    })
                    .when(show_res_col, |r| {
                        r.child(
                            widgets::mono(div())
                                .w(px(72.))
                                .flex_none()
                                .text_right()
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .child(entry.resolution.clone().unwrap_or_default()),
                        )
                    })
                    .child(
                        widgets::mono(div())
                            .w(px(84.))
                            .flex_none()
                            .text_right()
                            .text_size(px(12.))
                            .text_color(theme::ink_2())
                            .child(entry.size.map(format::bytes).unwrap_or_default()),
                    )
                    .when(show_mtime_col, |r| {
                        r.child(
                            widgets::mono(div())
                                .w(px(90.))
                                .flex_none()
                                .text_right()
                                .text_size(px(12.))
                                .text_color(theme::ink_3())
                                .child(
                                    entry.mtime.as_deref().map(compact_date).unwrap_or_default(),
                                ),
                        )
                    })
                    .child(
                        div()
                            .w(px(if entry.dir { 132. } else { 78. }))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(6.))
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "storage-hov-dl-{host:?}-{idx}"
                                    )))
                                    .invisible()
                                    .group_hover("st-row", |s| s.visible())
                                    .h(px(26.))
                                    .px(px(9.))
                                    .rounded(px(7.))
                                    .border_1()
                                    .border_color(theme::outline())
                                    .bg(theme::wash())
                                    .hover(|s| {
                                        s.bg(theme::alpha(theme::accent(), 0.16))
                                            .border_color(theme::alpha(theme::accent(), 0.50))
                                    })
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .text_size(px(11.5))
                                    .text_color(theme::ink())
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        if entry_dir {
                                            this.start_bulk_prepare(
                                                BulkDownloadSource::StorageFolder {
                                                    plugin_id: hover_pid.clone(),
                                                    account_id: hover_acc.clone(),
                                                    root: hover_root.clone(),
                                                    path: hover_path.clone(),
                                                },
                                                window,
                                                cx,
                                            );
                                        } else {
                                            this.enqueue_direct_single(
                                                DirectSingleReq {
                                                    plugin_id: Some(hover_pid.clone()),
                                                    account_id: hover_acc.clone(),
                                                    item: PlaceDownloadItem::StorageFile {
                                                        root: hover_root.clone(),
                                                        path: hover_path.clone(),
                                                        name: hover_name.clone(),
                                                    },
                                                    display_name: hover_name.clone(),
                                                    size: entry_size,
                                                    close_cmdk: host == DatasetHost::CmdKPreview,
                                                },
                                                window,
                                                cx,
                                            );
                                        }
                                    }))
                                    .child(Icon::new(IconName::Download).size(px(11.5)))
                                    .child(if entry.dir {
                                        tr!("下载整个文件夹", "下載整個資料夾", "Download folder")
                                    } else {
                                        tr!("下载", "下載", "Download")
                                    }),
                            )
                            .when(is_done, |tail| {
                                tail.child(
                                    div()
                                        .group_hover("st-row", |s| s.hidden())
                                        .text_size(px(11.5))
                                        .text_color(theme::ink_3())
                                        .child(tr!("已下载", "已下載", "Downloaded")),
                                )
                            })
                            .when(entry.dir, |tail| {
                                tail.child(
                                    div()
                                        .group_hover("st-row", |s| s.hidden())
                                        .text_color(theme::ink_3())
                                        .child(Icon::new(IconName::ChevronRight).size(px(14.))),
                                )
                            }),
                    )
                    .into_any_element();
                rows_vec.push(row_el);
            }

            div()
                .border_1()
                .border_color(theme::rule())
                .rounded(px(12.))
                .bg(theme::alpha(theme::ink(), 0.02))
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    div()
                        .min_h(px(30.))
                        .px(px(12.))
                        .bg(theme::sunken())
                        .border_b_1()
                        .border_color(theme::alpha(theme::ink(), 0.06))
                        .flex()
                        .items_center()
                        .gap(px(11.))
                        .text_size(px(11.5))
                        .text_color(theme::ink_3())
                        .child(div().w(px(16.)).flex_none())
                        .child(div().w(px(30.)).flex_none())
                        .child(div().flex_1().child(tr!("名称", "名稱", "Name")))
                        .when(show_duration_col, |h| {
                            h.child(
                                div()
                                    .w(px(72.))
                                    .text_right()
                                    .child(tr!("时长", "時長", "Duration")),
                            )
                        })
                        .when(show_res_col, |h| {
                            h.child(
                                div()
                                    .w(px(72.))
                                    .text_right()
                                    .child(tr!("画质", "畫質", "Quality")),
                            )
                        })
                        .child(
                            div()
                                .w(px(84.))
                                .text_right()
                                .when(sort_field == StorageSortField::Size, |c| {
                                    c.text_color(theme::accent())
                                })
                                .child(tr!("大小", "大小", "Size")),
                        )
                        .when(show_mtime_col, |h| {
                            h.child(
                                div()
                                    .w(px(90.))
                                    .text_right()
                                    .when(sort_field == StorageSortField::Mtime, |c| {
                                        c.text_color(theme::accent())
                                    })
                                    .child(tr!("修改时间", "修改時間", "Modified")),
                            )
                        })
                        .child(
                            div()
                                .w(px(if sorted.iter().any(|e| e.dir) {
                                    132.
                                } else {
                                    78.
                                }))
                                .flex_none(),
                        ),
                )
                .children(rows_vec)
                .when_some(view.next_cursor.map(str::to_owned), |tbl, cursor| {
                    let loading = view.loading_more;
                    tbl.child(
                        div()
                            .min_h(px(40.))
                            .px(px(14.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Button::new(
                                    SharedString::from(format!("storage-more-{host:?}")),
                                    if loading {
                                        tr!("正在加载更多…", "正在載入更多…", "Loading more…")
                                    } else {
                                        tr!("加载更多", "載入更多", "Load more")
                                    },
                                    Kind::Text,
                                )
                                .size(Size::Small)
                                .disabled(loading)
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.load_more_storage(host, cursor.clone(), window, cx);
                                    },
                                )),
                            ),
                    )
                })
                .into_any_element()
        };

        container.child(toolbar).child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(list_el)
                .overflow_y_scrollbar()
                .id(SharedString::from(format!("storage-scroll-{host:?}"))),
        )
    }

    /// 方向 A 媒体画廊视图：子目录横向快捷条 + 响应式 3 列/2 列 16:9 缩略图卡片网格。
    fn render_storage_media_grid(
        &mut self,
        view: &StorageFolderRenderCtx<'_>,
        sorted: &[&StorageEntry],
        ordered_file_paths: &[String],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let host = view.host;
        let ds = view.ds;
        let done_names = view.done_names;
        let cols = if view.narrow { 2usize } else { 3usize };

        let dirs: Vec<(usize, &StorageEntry)> = sorted
            .iter()
            .enumerate()
            .filter(|(_, e)| e.dir)
            .map(|(i, e)| (i, *e))
            .collect();
        let files: Vec<(usize, &StorageEntry)> = sorted
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.dir)
            .map(|(i, e)| (i, *e))
            .collect();

        let dir_strip = (!dirs.is_empty()).then(|| {
            let mut chips: Vec<AnyElement> = Vec::with_capacity(dirs.len());
            for (idx, entry) in dirs {
                let root_id = view.root.to_owned();
                let root_name = view.root_name.to_owned();
                let root_kind = view.root_kind;
                let entry_path = entry.path.clone();
                let entry_name = entry.name.clone();
                chips.push(
                    div()
                        .id(SharedString::from(format!(
                            "storage-grid-dir-{host:?}-{idx}"
                        )))
                        .h(px(36.))
                        .px(px(12.))
                        .rounded(px(9.))
                        .border_1()
                        .border_color(theme::rule())
                        .bg(theme::wash())
                        .hover(|s| s.bg(theme::hover()).border_color(theme::outline()))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.navigate_storage_dir(
                                host,
                                super::StorageDirNav {
                                    root: root_id.clone(),
                                    root_name: root_name.clone(),
                                    root_kind,
                                    path: entry_path.clone(),
                                },
                                window,
                                cx,
                            );
                        }))
                        .child(
                            Icon::new(IconName::Folder)
                                .size(px(15.))
                                .text_color(theme::accent()),
                        )
                        .child(
                            div()
                                .max_w(px(220.))
                                .truncate()
                                .text_size(px(13.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::ink())
                                .child(entry_name),
                        )
                        .into_any_element(),
                );
            }
            div().flex().flex_wrap().gap(px(8.)).children(chips)
        });

        let mut grid_rows: Vec<AnyElement> = Vec::new();
        for chunk in files.chunks(cols) {
            let mut row_cells: Vec<AnyElement> = Vec::with_capacity(cols);
            for &(idx, entry) in chunk {
                let checked = view.checked_paths.contains(&entry.path);
                let is_done = done_names.contains(&entry.name);
                let thumb_img = entry.thumb.as_deref().and_then(|url| {
                    self.images.get_or_queue_for_plugin(
                        Some(&ds.plugin_id),
                        ds.account_id.as_deref(),
                        url,
                    )
                });

                let entry_path_chk = entry.path.clone();
                let ordered_for_shift = ordered_file_paths.to_vec();

                let pid = ds.plugin_id.clone();
                let acc_id = ds.account_id.clone();
                let root_id = view.root.to_owned();
                let dl_path = entry.path.clone();
                let dl_name = entry.name.clone();
                let dl_size = entry.size;

                let thumb_box = div()
                    .relative()
                    .w_full()
                    .h(px(156.))
                    .bg(theme::sunken())
                    .overflow_hidden()
                    .child(if let Some(decoded) = thumb_img {
                        gpui_kit::img(decoded)
                            .size_full()
                            .object_fit(gpui_kit::ObjectFit::Cover)
                            .into_any_element()
                    } else {
                        render_artwork(
                            None,
                            &entry.path,
                            &entry.name,
                            ImageAspect::Wide,
                            360.,
                            156.,
                            0.,
                        )
                        .w_full()
                        .into_any_element()
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "storage-grid-chk-{host:?}-{idx}"
                            )))
                            .absolute()
                            .top(px(10.))
                            .left(px(10.))
                            .p(px(2.))
                            .rounded(px(6.))
                            .bg(theme::alpha(theme::moon(), 0.62))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(
                                move |this, event: &gpui_kit::ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_storage_check(
                                        host,
                                        &entry_path_chk,
                                        event.modifiers().shift,
                                        &ordered_for_shift,
                                        cx,
                                    );
                                },
                            ))
                            .child(render_checkbox(checked)),
                    )
                    .when(
                        entry.resolution.is_some() || entry.duration.is_some(),
                        |b| {
                            b.child(
                                div()
                                    .absolute()
                                    .right(px(8.))
                                    .bottom(px(8.))
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .when_some(entry.resolution.clone(), |row, res| {
                                        row.child(
                                            widgets::mono(div())
                                                .px(px(6.))
                                                .py(px(2.))
                                                .rounded(px(5.))
                                                .bg(theme::alpha(theme::moon(), 0.78))
                                                .border_1()
                                                .border_color(theme::alpha(theme::ink(), 0.14))
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme::accent())
                                                .child(res),
                                        )
                                    })
                                    .when_some(entry.duration, |row, dur| {
                                        row.child(
                                            widgets::mono(div())
                                                .px(px(6.))
                                                .py(px(2.))
                                                .rounded(px(5.))
                                                .bg(theme::alpha(theme::moon(), 0.78))
                                                .border_1()
                                                .border_color(theme::alpha(theme::ink(), 0.14))
                                                .text_size(px(10.5))
                                                .text_color(theme::ink())
                                                .child(format_duration_secs(dur)),
                                        )
                                    }),
                            )
                        },
                    );

                let mut sub_parts: Vec<String> = Vec::new();
                if let Some(sz) = entry.size {
                    sub_parts.push(format::bytes(sz));
                }
                if let Some(mt) = &entry.mtime {
                    sub_parts.push(compact_date(mt));
                }
                if is_done {
                    sub_parts.push(tr!("已下载", "已下載", "Downloaded").to_owned());
                }
                let sub_text = sub_parts.join(" · ");

                let card_path_toggle = entry.path.clone();
                let card_ordered = ordered_file_paths.to_vec();

                row_cells.push(
                    div()
                        .id(SharedString::from(format!(
                            "storage-grid-card-{host:?}-{idx}"
                        )))
                        .group("st-card")
                        .flex_1()
                        .min_w_0()
                        .rounded(px(12.))
                        .border_1()
                        .border_color(if checked {
                            theme::alpha(theme::accent(), 0.52)
                        } else {
                            theme::rule()
                        })
                        .bg(if checked {
                            theme::alpha(theme::accent(), 0.06)
                        } else {
                            theme::alpha(theme::ink(), 0.025)
                        })
                        .hover(|s| {
                            s.border_color(if checked {
                                theme::alpha(theme::accent(), 0.65)
                            } else {
                                theme::outline()
                            })
                            .bg(theme::wash())
                        })
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .cursor_pointer()
                        .on_click(
                            cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                                if let Some(d) = this.dataset_for_mut(host) {
                                    d.focused_row = idx;
                                }
                                this.toggle_storage_check(
                                    host,
                                    &card_path_toggle,
                                    event.modifiers().shift,
                                    &card_ordered,
                                    cx,
                                );
                            }),
                        )
                        .child(thumb_box)
                        .child(
                            div()
                                .px(px(12.))
                                .py(px(10.))
                                .flex()
                                .flex_col()
                                .gap(px(5.))
                                .child(
                                    div()
                                        .w_full()
                                        .truncate()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::ink())
                                        .child(entry.name.clone()),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.))
                                        .child(
                                            widgets::mono(div())
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(px(11.5))
                                                .text_color(theme::ink_3())
                                                .child(sub_text),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "storage-grid-dl-{host:?}-{idx}"
                                                )))
                                                .h(px(24.))
                                                .px(px(8.))
                                                .rounded(px(6.))
                                                .border_1()
                                                .border_color(theme::outline())
                                                .bg(theme::wash())
                                                .hover(|s| {
                                                    s.border_color(theme::alpha(
                                                        theme::accent(),
                                                        0.5,
                                                    ))
                                                    .bg(theme::alpha(theme::accent(), 0.14))
                                                    .text_color(theme::ink())
                                                })
                                                .flex_none()
                                                .flex()
                                                .items_center()
                                                .text_size(px(11.5))
                                                .text_color(theme::ink_2())
                                                .cursor_pointer()
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation();
                                                })
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        cx.stop_propagation();
                                                        this.enqueue_direct_single(
                                                            DirectSingleReq {
                                                                plugin_id: Some(pid.clone()),
                                                                account_id: acc_id.clone(),
                                                                item:
                                                                    PlaceDownloadItem::StorageFile {
                                                                        root: root_id.clone(),
                                                                        path: dl_path.clone(),
                                                                        name: dl_name.clone(),
                                                                    },
                                                                display_name: dl_name.clone(),
                                                                size: dl_size,
                                                                close_cmdk: host
                                                                    == DatasetHost::CmdKPreview,
                                                            },
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                ))
                                                .child(tr!("下载", "下載", "Download")),
                                        ),
                                ),
                        )
                        .into_any_element(),
                );
            }
            while row_cells.len() < cols {
                row_cells.push(div().flex_1().min_w_0().into_any_element());
            }
            grid_rows.push(
                div()
                    .w_full()
                    .flex()
                    .items_stretch()
                    .gap(px(14.))
                    .children(row_cells)
                    .into_any_element(),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .pb(px(12.))
            .children(dir_strip)
            .children(grid_rows)
            .when_some(view.next_cursor.map(str::to_owned), |col, cursor| {
                let loading = view.loading_more;
                col.child(
                    div()
                        .min_h(px(40.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            Button::new(
                                SharedString::from(format!("storage-grid-more-{host:?}")),
                                if loading {
                                    tr!("正在加载更多…", "正在載入更多…", "Loading more…")
                                } else {
                                    tr!("加载更多", "載入更多", "Load more")
                                },
                                Kind::Text,
                            )
                            .size(Size::Small)
                            .disabled(loading)
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.load_more_storage(host, cursor.clone(), window, cx);
                                },
                            )),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_generic_page_body(
        &mut self,
        mut container: Div,
        ctx: GenericPageRenderCtx<'_>,
        cx: &mut Context<Self>,
    ) -> Div {
        let GenericPageRenderCtx {
            host,
            narrow,
            ds,
            page,
            next_cursor,
            loading_more,
            collapsed_sections,
            checked_ids,
            filter_input,
            done_names,
        } = ctx;
        // 1. 可选头部卡片（CmdK 紧凑预览下采用紧凑卡片，位置舞台采用标准头部）
        if let Some(header) = &page.header {
            let hdr_el = self.render_generic_header(
                &ds.plugin_id,
                ds.account_id.as_deref(),
                header,
                host == DatasetHost::CmdKPreview,
            );
            container = container.child(hdr_el);
        }

        let has_list_target = matches!(
            &ds.body,
            DatasetBody::Generic { target, .. } if !target.trim().is_empty()
        );

        // 2. 可选页签条（tabs <= 12；仅在有明确 list target 时渲染，避免 generic.search 产生无目标死按钮）
        if has_list_target && let Some(tabs) = &page.tabs {
            let current_val = tabs.value.clone();
            let tabs_bar = div()
                .flex_none()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(4.))
                .border_b_1()
                .border_color(theme::rule())
                .when_some(tabs.label.as_ref(), |row, lbl| {
                    row.child(
                        div()
                            .mr(px(6.))
                            .text_size(px(12.))
                            .text_color(theme::ink_3())
                            .child(lbl.clone()),
                    )
                })
                .children(tabs.options.iter().map(|opt| {
                    let on = opt.id == current_val;
                    let target_id = opt.id.clone();
                    let label = opt.label.clone();
                    let count = opt.count;
                    div()
                        .id(SharedString::from(format!(
                            "generic-tab-{host:?}-{target_id}"
                        )))
                        .h(px(34.))
                        .px(px(12.))
                        .border_b_2()
                        .border_color(if on {
                            theme::alpha(theme::accent(), 0.9)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .when(on, |t| t.bg(theme::alpha(theme::accent(), 0.08)))
                        .hover(|s| s.bg(theme::wash()))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_size(px(13.))
                        .text_color(if on { theme::ink() } else { theme::ink_2() })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.apply_generic_tab_change(host, target_id.clone(), window, cx);
                        }))
                        .child(label)
                        .when_some(count, |t, c| {
                            t.child(
                                widgets::mono(div())
                                    .text_size(px(11.))
                                    .text_color(if on { theme::accent() } else { theme::ink_3() })
                                    .child(c.to_string()),
                            )
                        })
                }));
            container = container.child(tabs_bar);
        }

        // 3. 筛选器（filters <= 4，select / multi / toggle）、排序与即时过滤
        let has_controls = !page.filters.is_empty()
            || (has_list_target && page.sort.is_some())
            || host == DatasetHost::PlacesStage;
        if has_controls {
            let mut ctrl_row = div()
                .flex_none()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.));
            for filter in &page.filters {
                ctrl_row = ctrl_row.child(self.render_generic_filter_group(host, filter, cx));
            }
            if host == DatasetHost::PlacesStage {
                ctrl_row = ctrl_row.child(render_inline_filter_box(
                    filter_input,
                    !ds.filter_query.is_empty(),
                    host,
                    cx,
                ));
            }
            ctrl_row = ctrl_row.child(div().flex_1());
            if has_list_target
                && let Some(sort) = &page.sort
                && let Some(active_opt) = sort
                    .options
                    .iter()
                    .find(|o| o.id == sort.value)
                    .or_else(|| sort.options.first())
            {
                let next_opt = sort
                    .options
                    .iter()
                    .cycle()
                    .skip_while(|o| o.id != active_opt.id)
                    .nth(1)
                    .unwrap_or(active_opt)
                    .id
                    .clone();
                let active_label = active_opt.label.clone();
                ctrl_row = ctrl_row.child(
                    div()
                        .id(SharedString::from(format!("generic-sort-{host:?}")))
                        .h(px(30.))
                        .px(px(10.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(theme::outline())
                        .bg(theme::wash())
                        .hover(|s| s.bg(theme::hover()))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .text_size(px(12.))
                        .text_color(theme::ink_2())
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.apply_generic_sort_change(host, next_opt.clone(), window, cx);
                        }))
                        .child(
                            div()
                                .text_color(theme::ink_3())
                                .child(tr!("排序", "排序", "Sort")),
                        )
                        .child(div().text_color(theme::ink()).child(active_label)),
                );
            }
            container = container.child(ctrl_row);
        }

        // 4. 分节（sections）：支持折叠以及 rows / grid / chips 三种受控视图
        let q = ds.filter_query.trim().to_ascii_lowercase();
        let allow_multi_check = page.select == GenericSelectMode::Multi
            || host == DatasetHost::CmdKPreview
            || !checked_ids.is_empty();
        let ordered_download_ids: Vec<String> = page
            .sections
            .iter()
            .enumerate()
            .filter(|(idx, _)| !collapsed_sections.contains(idx))
            .flat_map(|(_, sec)| sec.items.iter())
            .filter(|item| generic_item_to_download(item).is_some())
            .map(|item| item.id.clone())
            .collect();

        let mut section_els: Vec<AnyElement> = Vec::new();
        let mut running_focus_idx = 0usize;

        for (s_idx, section) in page.sections.iter().enumerate() {
            let is_collapsed = collapsed_sections.contains(&s_idx);
            let effective_view = section.view.unwrap_or(page.view);
            let filtered_items: Vec<&GenericItem> = section
                .items
                .iter()
                .filter(|item| {
                    q.is_empty()
                        || item.title.to_ascii_lowercase().contains(&q)
                        || item
                            .subtitle
                            .as_deref()
                            .is_some_and(|s| s.to_ascii_lowercase().contains(&q))
                })
                .collect();

            if section.title.is_none() && filtered_items.is_empty() {
                continue;
            }

            let mut sec_box = div().flex().flex_col().gap(px(8.));

            if let Some(sec_title) = &section.title {
                let count_num = section.count.unwrap_or(section.items.len() as u64);
                let caption_text = section.caption.clone();
                sec_box = sec_box.child(
                    div()
                        .id(SharedString::from(format!(
                            "generic-sec-hdr-{host:?}-{s_idx}"
                        )))
                        .px(px(6.))
                        .py(px(4.))
                        .rounded(px(8.))
                        .hover(|s| s.bg(theme::wash()))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(d) = this.dataset_for_mut(host)
                                && let DatasetBody::Generic {
                                    collapsed_sections: cs,
                                    ..
                                } = &mut d.body
                            {
                                if !cs.remove(&s_idx) {
                                    cs.insert(s_idx);
                                }
                                cx.notify();
                            }
                        }))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme::ink_3())
                                .child(if is_collapsed { "▸" } else { "▾" }),
                        )
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::ink())
                                .child(sec_title.clone()),
                        )
                        .when_some(caption_text, |h, cap| {
                            h.child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme::ink_3())
                                    .child(cap),
                            )
                        })
                        .child(div().flex_1())
                        .child(
                            widgets::mono(div())
                                .text_size(px(11.5))
                                .text_color(theme::ink_3())
                                .child(tr_format!(
                                    "{count_num} 项",
                                    "{count_num} 項",
                                    "{count_num} items"
                                )),
                        ),
                );
            }

            if !is_collapsed && !filtered_items.is_empty() {
                let view_el = match effective_view {
                    GenericView::Rows => self.render_generic_rows(
                        GenericRowsRenderCtx {
                            host,
                            narrow,
                            ds,
                            columns: &page.columns,
                            items: &filtered_items,
                            allow_multi_check,
                            checked_ids,
                            ordered_download_ids: &ordered_download_ids,
                            done_names,
                        },
                        &mut running_focus_idx,
                        cx,
                    ),
                    GenericView::Grid => self.render_generic_grid(
                        GenericGridRenderCtx {
                            host,
                            ds,
                            items: &filtered_items,
                            allow_multi_check,
                            checked_ids,
                            ordered_download_ids: &ordered_download_ids,
                        },
                        &mut running_focus_idx,
                        cx,
                    ),
                    GenericView::Chips => self.render_generic_chips(
                        host,
                        ds,
                        &filtered_items,
                        &mut running_focus_idx,
                        cx,
                    ),
                };
                sec_box = sec_box.child(view_el);
            }
            section_els.push(sec_box.into_any_element());
        }

        if section_els.is_empty() {
            section_els.push(render_empty_hint(tr!(
                "暂无可显示条目",
                "暫無可顯示項目",
                "No items to display"
            )));
        }

        if let Some(cursor) = next_cursor.map(str::to_owned) {
            section_els.push(
                div()
                    .py(px(6.))
                    .flex()
                    .justify_center()
                    .child(
                        Button::new(
                            SharedString::from(format!("generic-more-{host:?}")),
                            if loading_more {
                                tr!("正在加载更多…", "正在載入更多…", "Loading more…")
                            } else {
                                tr!("加载更多", "載入更多", "Load more")
                            },
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .disabled(loading_more)
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.load_more_generic(host, cursor.clone(), window, cx);
                            },
                        )),
                    )
                    .into_any_element(),
            );
        }

        container.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(px(14.))
                .children(section_els)
                .overflow_y_scrollbar()
                .id(SharedString::from(format!("generic-scroll-{host:?}"))),
        )
    }

    fn render_generic_header(
        &mut self,
        plugin_id: &str,
        account_id: Option<&str>,
        header: &GenericHeader,
        compact: bool,
    ) -> Div {
        let art = header.image.as_ref().map(|img_spec| {
            let decoded =
                self.images
                    .get_or_queue_for_plugin(Some(plugin_id), account_id, &img_spec.url);
            let (w, h, r) = match (img_spec.aspect, compact) {
                (ImageAspect::Poster, true) => (46., 68., 8.),
                (ImageAspect::Poster, false) => (72., 108., 10.),
                (ImageAspect::Wide, true) => (72., 42., 8.),
                (ImageAspect::Wide, false) => (112., 64., 10.),
                (ImageAspect::Square | ImageAspect::Icon, true) => (42., 42., 10.),
                (ImageAspect::Square | ImageAspect::Icon, false) => (52., 52., 12.),
            };
            render_artwork(
                decoded,
                &header.title,
                &header.title,
                img_spec.aspect,
                w,
                h,
                r,
            )
        });
        let attrs_summary = summarize_header_attrs(&header.attrs);

        div()
            .flex_none()
            .flex()
            .items_start()
            .gap(px(if compact { 12. } else { 14. }))
            .children(art)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_baseline()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(if compact { 15.5 } else { 18.5 }))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink())
                                    .child(header.title.clone()),
                            )
                            .when_some(header.subtitle.as_ref(), |row, sub| {
                                row.child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(theme::ink_3())
                                        .child(sub.clone()),
                                )
                            }),
                    )
                    .when_some(header.description.as_ref(), |col, desc| {
                        col.child(
                            div()
                                .max_w(px(680.))
                                .line_clamp(if compact { 2 } else { 3 })
                                .text_size(px(12.5))
                                .line_height(px(19.))
                                .text_color(theme::ink_2())
                                .child(desc.clone()),
                        )
                    })
                    .when_some(attrs_summary, |col, meta| {
                        col.child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::ink_3())
                                .child(meta),
                        )
                    }),
            )
    }

    fn render_generic_filter_group(
        &self,
        host: DatasetHost,
        filter: &GenericFilter,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let f_label = crate::i18n::plugin(&filter.label, &filter.label_i18n).to_owned();
        let fid = filter.id.clone();

        match filter.kind {
            GenericFilterKind::Toggle => {
                let on = filter
                    .value
                    .as_ref()
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let toggle_id = fid.clone();
                div()
                    .id(SharedString::from(format!("gfilter-toggle-{host:?}-{fid}")))
                    .h(px(30.))
                    .px(px(10.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if on {
                        theme::alpha(theme::accent(), 0.50)
                    } else {
                        theme::outline()
                    })
                    .bg(if on {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        theme::wash()
                    })
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.))
                    .text_color(if on { theme::ink() } else { theme::ink_2() })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_generic_filter_change(
                            host,
                            &toggle_id,
                            serde_json::Value::Bool(!on),
                            window,
                            cx,
                        );
                    }))
                    .child(
                        div()
                            .w(px(22.))
                            .h(px(13.))
                            .rounded(px(6.5))
                            .bg(if on {
                                theme::alpha(theme::accent(), 0.60)
                            } else {
                                theme::rule()
                            })
                            .px(px(2.))
                            .flex()
                            .items_center()
                            .when(on, |sw| sw.justify_end())
                            .child(div().size(px(9.)).rounded_full().bg(if on {
                                theme::core()
                            } else {
                                theme::ink_3()
                            })),
                    )
                    .child(f_label)
                    .into_any_element()
            }
            GenericFilterKind::Select | GenericFilterKind::Multi => {
                let is_multi = filter.kind == GenericFilterKind::Multi;
                let selected_set: BTreeSet<String> = match &filter.value {
                    Some(serde_json::Value::String(s)) => BTreeSet::from([s.clone()]),
                    Some(serde_json::Value::Array(arr)) => arr
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect(),
                    _ => BTreeSet::new(),
                };
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        div()
                            .mr(px(2.))
                            .text_size(px(12.))
                            .text_color(theme::ink_3())
                            .child(f_label),
                    )
                    .children(filter.options.iter().map(|opt| {
                        let opt_id = opt.id.clone();
                        let opt_lbl = crate::i18n::plugin(&opt.label, &opt.label_i18n).to_owned();
                        let on = selected_set.contains(&opt_id);
                        let cur_set = selected_set.clone();
                        let fid_clone = fid.clone();
                        filter_pill(
                            SharedString::from(format!("gfilter-opt-{host:?}-{fid}-{opt_id}")),
                            opt_lbl,
                            None,
                            on,
                            cx.listener(move |this, _, window, cx| {
                                let next_val = if is_multi {
                                    let mut next = cur_set.clone();
                                    if !next.remove(&opt_id) {
                                        next.insert(opt_id.clone());
                                    }
                                    serde_json::Value::Array(
                                        next.into_iter().map(serde_json::Value::String).collect(),
                                    )
                                } else {
                                    serde_json::Value::String(opt_id.clone())
                                };
                                this.apply_generic_filter_change(
                                    host, &fid_clone, next_val, window, cx,
                                );
                            }),
                        )
                    }))
                    .into_any_element()
            }
        }
    }

    fn render_generic_rows(
        &mut self,
        ctx: GenericRowsRenderCtx<'_>,
        running_focus_idx: &mut usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let GenericRowsRenderCtx {
            host,
            narrow,
            ds,
            columns,
            items,
            allow_multi_check,
            checked_ids,
            ordered_download_ids,
            done_names,
        } = ctx;
        let shown_cols: Vec<AttrKey> = if narrow {
            columns.iter().copied().take(1).collect()
        } else {
            columns.iter().copied().take(3).collect()
        };
        let has_any_image = items.iter().any(|item| item.image.is_some());

        let mut row_els: Vec<AnyElement> = Vec::with_capacity(items.len());
        for item in items {
            let focus_idx = *running_focus_idx;
            *running_focus_idx += 1;

            let dl_item = generic_item_to_download(item);
            let is_downloadable = dl_item.is_some();
            let checked = is_downloadable && checked_ids.contains(&item.id);
            let focused = focus_idx == ds.focused_row;
            let is_done = is_downloadable && done_names.contains(&item.title);

            let chk_cell: AnyElement = if allow_multi_check {
                if is_downloadable {
                    let item_id = item.id.clone();
                    let ordered = ordered_download_ids.to_vec();
                    div()
                        .id(SharedString::from(format!(
                            "chk-generic-{host:?}-{}",
                            item.id
                        )))
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(
                            cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                                cx.stop_propagation();
                                this.toggle_generic_check(
                                    host,
                                    &item_id,
                                    event.modifiers().shift,
                                    &ordered,
                                    cx,
                                );
                            }),
                        )
                        .child(render_checkbox(checked))
                        .into_any_element()
                } else {
                    div().w(px(16.)).h(px(16.)).flex_none().into_any_element()
                }
            } else {
                div().into_any_element()
            };

            let leading_visual: AnyElement = if let Some(img_spec) = &item.image {
                let decoded = self.images.get_or_queue_for_plugin(
                    Some(&ds.plugin_id),
                    ds.account_id.as_deref(),
                    &img_spec.url,
                );
                let (w, h) = match img_spec.aspect {
                    ImageAspect::Wide => (60., 34.),
                    ImageAspect::Poster => (34., 50.),
                    ImageAspect::Square | ImageAspect::Icon => (32., 32.),
                };
                render_artwork(decoded, &item.id, &item.title, img_spec.aspect, w, h, 7.)
                    .into_any_element()
            } else if is_downloadable {
                widgets::mono(div())
                    .w(px(30.))
                    .h(px(30.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::wash())
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(8.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::ink_2())
                    .child(file_ext_badge(&item.title))
                    .into_any_element()
            } else {
                render_glyph(&item.title).into_any_element()
            };

            let open_spec = item.open.clone();
            let item_title = item.title.clone();
            let item_size = extract_attr_size(&item.attrs);
            let pid = ds.plugin_id.clone();
            let acc_id = ds.account_id.clone();
            let dl_for_click = dl_item.clone();
            let dl_for_btn = dl_item;
            let pid_btn = pid.clone();
            let acc_btn = acc_id.clone();
            let title_btn = item_title.clone();

            let row = div()
                .id(SharedString::from(format!(
                    "generic-row-{host:?}-{}",
                    item.id
                )))
                .group("gen-row")
                .min_h(px(if has_any_image { 50. } else { 44. }))
                .px(px(12.))
                .border_b_1()
                .border_color(theme::alpha(theme::ink(), 0.06))
                .when(checked || focused, |r| {
                    r.bg(theme::alpha(
                        theme::accent(),
                        if checked { 0.11 } else { 0.06 },
                    ))
                })
                .hover(|s| s.bg(theme::alpha(theme::ink(), 0.05)))
                .flex()
                .items_center()
                .gap(px(11.))
                .cursor_pointer()
                .on_click(
                    cx.listener(move |this, event: &gpui_kit::ClickEvent, window, cx| {
                        if let Some(d) = this.dataset_for_mut(host) {
                            d.focused_row = focus_idx;
                        }
                        match &open_spec {
                            GenericItemOpen::Page { target }
                            | GenericItemOpen::Expand { target } => {
                                this.navigate_generic_target(
                                    host,
                                    target.clone(),
                                    Some(item_title.clone()),
                                    window,
                                    cx,
                                );
                            }
                            GenericItemOpen::Download { .. } => {
                                if event.click_count() >= 2
                                    && let Some(dl) = dl_for_click.clone()
                                {
                                    this.enqueue_direct_single(
                                        DirectSingleReq {
                                            plugin_id: Some(pid.clone()),
                                            account_id: acc_id.clone(),
                                            item: dl,
                                            display_name: item_title.clone(),
                                            size: item_size,
                                            close_cmdk: host == DatasetHost::CmdKPreview,
                                        },
                                        window,
                                        cx,
                                    );
                                } else if allow_multi_check {
                                    cx.notify();
                                } else if let Some(dl) = dl_for_click.clone() {
                                    this.enqueue_direct_single(
                                        DirectSingleReq {
                                            plugin_id: Some(pid.clone()),
                                            account_id: acc_id.clone(),
                                            item: dl,
                                            display_name: item_title.clone(),
                                            size: item_size,
                                            close_cmdk: host == DatasetHost::CmdKPreview,
                                        },
                                        window,
                                        cx,
                                    );
                                }
                            }
                        }
                    }),
                )
                .when(allow_multi_check, |r| r.child(chk_cell))
                .child(leading_visual)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .min_w_0()
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if is_done {
                                            theme::ink_3()
                                        } else {
                                            theme::ink()
                                        })
                                        .child(item.title.clone()),
                                )
                                .children(item.badges.iter().enumerate().map(|(b_i, badge)| {
                                    render_badge(badge.clone(), item.preselect && b_i == 0)
                                })),
                        )
                        .when_some(item.subtitle.as_ref(), |col, sub| {
                            col.child(
                                div()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .text_color(theme::ink_3())
                                    .child(sub.clone()),
                            )
                        }),
                )
                .children(shown_cols.iter().map(|col_key| {
                    let val_opt = item.attrs.0.get(col_key);
                    if *col_key == AttrKey::Seeders
                        && let Some(solen_app::plugin::AttrValue::Int(seeders)) = val_opt
                    {
                        return div()
                            .w(px(100.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(6.))
                            .child(render_seeders_health(*seeders))
                            .child(
                                widgets::mono(div())
                                    .text_size(px(12.))
                                    .text_color(theme::ink_2())
                                    .child(seeders.to_string()),
                            )
                            .into_any_element();
                    }
                    let formatted = val_opt
                        .map(|v| format_attr_value(*col_key, v))
                        .unwrap_or_default();
                    widgets::mono(div())
                        .w(px(86.))
                        .flex_none()
                        .text_right()
                        .text_size(px(12.))
                        .text_color(theme::ink_2())
                        .child(formatted)
                        .into_any_element()
                }))
                .child(
                    div()
                        .w(px(72.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_end()
                        .when_some(dl_for_btn, |tail, dl| {
                            tail.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "gen-hov-dl-{host:?}-{}",
                                        item.id
                                    )))
                                    .invisible()
                                    .group_hover("gen-row", |s| s.visible())
                                    .h(px(26.))
                                    .px(px(9.))
                                    .rounded(px(7.))
                                    .border_1()
                                    .border_color(theme::outline())
                                    .bg(theme::wash())
                                    .hover(|s| {
                                        s.bg(theme::alpha(theme::accent(), 0.16))
                                            .border_color(theme::alpha(theme::accent(), 0.50))
                                    })
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .text_size(px(11.5))
                                    .text_color(theme::ink())
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.enqueue_direct_single(
                                            DirectSingleReq {
                                                plugin_id: Some(pid_btn.clone()),
                                                account_id: acc_btn.clone(),
                                                item: dl.clone(),
                                                display_name: title_btn.clone(),
                                                size: item_size,
                                                close_cmdk: host == DatasetHost::CmdKPreview,
                                            },
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(Icon::new(IconName::Download).size(px(11.5)))
                                    .child(tr!("下载", "下載", "Download")),
                            )
                        })
                        .when(is_done, |tail| {
                            tail.child(
                                div()
                                    .group_hover("gen-row", |s| s.hidden())
                                    .text_size(px(11.5))
                                    .text_color(theme::ink_3())
                                    .child(tr!("已下载", "已下載", "Downloaded")),
                            )
                        })
                        .when(!is_downloadable, |tail| {
                            tail.child(
                                Icon::new(IconName::ChevronRight)
                                    .size(px(14.))
                                    .text_color(theme::ink_3()),
                            )
                        }),
                );
            row_els.push(row.into_any_element());
        }

        div()
            .border_1()
            .border_color(theme::rule())
            .rounded(px(12.))
            .bg(theme::alpha(theme::ink(), 0.02))
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .min_h(px(30.))
                    .px(px(12.))
                    .bg(theme::sunken())
                    .border_b_1()
                    .border_color(theme::alpha(theme::ink(), 0.06))
                    .flex()
                    .items_center()
                    .gap(px(11.))
                    .text_size(px(11.5))
                    .text_color(theme::ink_3())
                    .when(allow_multi_check, |h| h.child(div().w(px(16.)).flex_none()))
                    .child(
                        div()
                            .w(px(if has_any_image { 60. } else { 30. }))
                            .flex_none(),
                    )
                    .child(div().flex_1().child(tr!("名称", "名稱", "Name")))
                    .children(shown_cols.iter().map(|col_key| {
                        div()
                            .w(px(if *col_key == AttrKey::Seeders {
                                100.
                            } else {
                                86.
                            }))
                            .flex_none()
                            .text_right()
                            .child(attr_column_label(*col_key))
                    }))
                    .child(div().w(px(72.)).flex_none()),
            )
            .children(row_els)
            .into_any_element()
    }

    fn render_generic_grid(
        &mut self,
        ctx: GenericGridRenderCtx<'_>,
        running_focus_idx: &mut usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let GenericGridRenderCtx {
            host,
            ds,
            items,
            allow_multi_check,
            checked_ids,
            ordered_download_ids,
        } = ctx;
        let mut cards: Vec<AnyElement> = Vec::with_capacity(items.len());
        for item in items {
            let focus_idx = *running_focus_idx;
            *running_focus_idx += 1;

            let dl_item = generic_item_to_download(item);
            let is_downloadable = dl_item.is_some();
            let checked = is_downloadable && checked_ids.contains(&item.id);
            let focused = focus_idx == ds.focused_row;

            let aspect = item
                .image
                .as_ref()
                .map_or(ImageAspect::Poster, |img| img.aspect);
            let decoded = item.image.as_ref().and_then(|img| {
                self.images.get_or_queue_for_plugin(
                    Some(&ds.plugin_id),
                    ds.account_id.as_deref(),
                    &img.url,
                )
            });
            let (card_w, art_h) = match aspect {
                ImageAspect::Poster => (142., 208.),
                ImageAspect::Wide => (196., 110.),
                ImageAspect::Square | ImageAspect::Icon => (142., 142.),
            };

            let open_spec = item.open.clone();
            let item_title = item.title.clone();
            let item_size = extract_attr_size(&item.attrs);
            let pid = ds.plugin_id.clone();
            let acc_id = ds.account_id.clone();
            let item_id = item.id.clone();
            let ordered = ordered_download_ids.to_vec();

            let card = div()
                .id(SharedString::from(format!(
                    "generic-grid-{host:?}-{}",
                    item.id
                )))
                .w(px(card_w))
                .p(px(6.))
                .rounded(px(12.))
                .border_1()
                .border_color(if checked || focused {
                    theme::alpha(theme::accent(), 0.55)
                } else {
                    gpui_kit::transparent_black()
                })
                .when(checked || focused, |c| {
                    c.bg(theme::alpha(theme::accent(), 0.08))
                })
                .hover(|s| s.bg(theme::wash()))
                .flex()
                .flex_col()
                .gap(px(6.))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(d) = this.dataset_for_mut(host) {
                        d.focused_row = focus_idx;
                    }
                    match &open_spec {
                        GenericItemOpen::Page { target } | GenericItemOpen::Expand { target } => {
                            this.navigate_generic_target(
                                host,
                                target.clone(),
                                Some(item_title.clone()),
                                window,
                                cx,
                            );
                        }
                        GenericItemOpen::Download { .. } => {
                            if let Some(dl) = dl_item.clone() {
                                this.enqueue_direct_single(
                                    DirectSingleReq {
                                        plugin_id: Some(pid.clone()),
                                        account_id: acc_id.clone(),
                                        item: dl,
                                        display_name: item_title.clone(),
                                        size: item_size,
                                        close_cmdk: host == DatasetHost::CmdKPreview,
                                    },
                                    window,
                                    cx,
                                );
                            }
                        }
                    }
                }))
                .child(
                    div()
                        .relative()
                        .child(render_artwork(
                            decoded,
                            &item.id,
                            &item.title,
                            aspect,
                            card_w - 12.,
                            art_h,
                            9.,
                        ))
                        .when_some(item.badges.first(), |art_box, badge| {
                            art_box.child(
                                div()
                                    .absolute()
                                    .left(px(6.))
                                    .top(px(6.))
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded(px(5.))
                                    .bg(theme::alpha(gpui_kit::black(), 0.62))
                                    .border_1()
                                    .border_color(theme::alpha(theme::ink(), 0.18))
                                    .text_size(px(10.5))
                                    .text_color(theme::ink())
                                    .child(badge.clone()),
                            )
                        })
                        .when(allow_multi_check && is_downloadable, |art_box| {
                            art_box.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "grid-chk-{host:?}-{}",
                                        item.id
                                    )))
                                    .absolute()
                                    .right(px(6.))
                                    .top(px(6.))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(
                                        move |this, event: &gpui_kit::ClickEvent, _, cx| {
                                            cx.stop_propagation();
                                            this.toggle_generic_check(
                                                host,
                                                &item_id,
                                                event.modifiers().shift,
                                                &ordered,
                                                cx,
                                            );
                                        },
                                    ))
                                    .child(render_checkbox(checked)),
                            )
                        }),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::ink())
                        .child(item.title.clone()),
                )
                .when_some(item.subtitle.as_ref(), |c, sub| {
                    c.child(
                        div()
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(theme::ink_3())
                            .child(sub.clone()),
                    )
                });
            cards.push(card.into_any_element());
        }

        div()
            .flex()
            .flex_wrap()
            .gap(px(12.))
            .children(cards)
            .into_any_element()
    }

    fn render_generic_chips(
        &self,
        host: DatasetHost,
        ds: &DatasetState,
        items: &[&GenericItem],
        running_focus_idx: &mut usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut chips: Vec<AnyElement> = Vec::with_capacity(items.len());
        for item in items {
            let focus_idx = *running_focus_idx;
            *running_focus_idx += 1;
            let focused = focus_idx == ds.focused_row;
            let open_spec = item.open.clone();
            let dl_item = generic_item_to_download(item);
            let item_title = item.title.clone();
            let item_size = extract_attr_size(&item.attrs);
            let pid = ds.plugin_id.clone();
            let acc_id = ds.account_id.clone();

            let chip = div()
                .id(SharedString::from(format!(
                    "generic-chip-{host:?}-{}",
                    item.id
                )))
                .h(px(34.))
                .px(px(13.))
                .rounded(px(9.))
                .border_1()
                .border_color(if focused {
                    theme::alpha(theme::accent(), 0.6)
                } else {
                    theme::outline()
                })
                .bg(if focused {
                    theme::alpha(theme::accent(), 0.14)
                } else {
                    theme::wash()
                })
                .hover(|s| s.bg(theme::hover()))
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::ink())
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(d) = this.dataset_for_mut(host) {
                        d.focused_row = focus_idx;
                    }
                    match &open_spec {
                        GenericItemOpen::Page { target } | GenericItemOpen::Expand { target } => {
                            this.navigate_generic_target(
                                host,
                                target.clone(),
                                Some(item_title.clone()),
                                window,
                                cx,
                            );
                        }
                        GenericItemOpen::Download { .. } => {
                            if let Some(dl) = dl_item.clone() {
                                this.enqueue_direct_single(
                                    DirectSingleReq {
                                        plugin_id: Some(pid.clone()),
                                        account_id: acc_id.clone(),
                                        item: dl,
                                        display_name: item_title.clone(),
                                        size: item_size,
                                        close_cmdk: host == DatasetHost::CmdKPreview,
                                    },
                                    window,
                                    cx,
                                );
                            }
                        }
                    }
                }))
                .child(item.title.clone())
                .when_some(item.badges.first(), |c, b| {
                    c.child(
                        widgets::mono(div())
                            .text_size(px(11.))
                            .text_color(theme::ink_3())
                            .child(b.clone()),
                    )
                });
            chips.push(chip.into_any_element());
        }

        div()
            .flex()
            .flex_wrap()
            .gap(px(8.))
            .children(chips)
            .into_any_element()
    }

    fn render_download_batch_body(
        &self,
        container: Div,
        ctx: DownloadBatchRenderCtx<'_>,
        cx: &mut Context<Self>,
    ) -> Div {
        let DownloadBatchRenderCtx {
            host,
            narrow,
            ds,
            title,
            subtitle,
            items,
            checked_indices,
        } = ctx;
        let total = items.len();
        let header = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(10.))
            .child(render_glyph(&ds.plugin_name))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(14.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title.to_owned()),
                    )
                    .when_some(subtitle, |m, s| {
                        m.child(
                            div()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::ink_3())
                                .child(s.to_owned()),
                        )
                    }),
            )
            .child(render_badge(
                tr_format!("{total} 个文件", "{total} 個檔案", "{total} files"),
                false,
            ));

        let rows: Vec<AnyElement> = items
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                let checked = checked_indices.contains(&idx);
                let focused = idx == ds.focused_row;
                let name = item.title.clone().unwrap_or_else(|| item.url.clone());

                div()
                    .id(SharedString::from(format!("dl-batch-row-{host:?}-{idx}")))
                    .min_h(px(44.))
                    .px(px(12.))
                    .border_b_1()
                    .border_color(theme::alpha(theme::ink(), 0.06))
                    .when(checked || focused, |r| {
                        r.bg(theme::alpha(
                            theme::accent(),
                            if checked { 0.11 } else { 0.05 },
                        ))
                    })
                    .hover(|s| s.bg(theme::alpha(theme::ink(), 0.05)))
                    .flex()
                    .items_center()
                    .gap(px(11.))
                    .cursor_pointer()
                    .on_click(
                        cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                            this.toggle_batch_index_check(
                                host,
                                idx,
                                event.modifiers().shift,
                                total,
                                cx,
                            );
                        }),
                    )
                    .child(render_checkbox(checked))
                    .child(
                        widgets::mono(div())
                            .w(px(30.))
                            .h(px(30.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(theme::rule())
                            .bg(theme::wash())
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(8.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink_2())
                            .child(file_ext_badge(&name)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(name),
                    )
                    .when(!narrow, |r| {
                        r.child(
                            widgets::mono(div())
                                .w(px(76.))
                                .flex_none()
                                .text_right()
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .child(
                                    item.duration
                                        .map(|d| format_duration_secs(d.round() as u64))
                                        .unwrap_or_default(),
                                ),
                        )
                    })
                    .child(
                        widgets::mono(div())
                            .w(px(84.))
                            .flex_none()
                            .text_right()
                            .text_size(px(12.))
                            .text_color(theme::ink_2())
                            .child(item.size.map(format::bytes).unwrap_or_default()),
                    )
                    .into_any_element()
            })
            .collect();

        container.child(header).child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .border_1()
                        .border_color(theme::rule())
                        .rounded(px(12.))
                        .bg(theme::alpha(theme::ink(), 0.02))
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .children(rows),
                )
                .overflow_y_scrollbar()
                .id(SharedString::from(format!("dl-batch-scroll-{host:?}"))),
        )
    }

    /// 渲染位置舞台底部的批量结算栏（对齐设计稿 `.dock`）。
    pub(super) fn render_places_settlement_dock(&self, cx: &Context<Self>) -> Option<Div> {
        let ds = self.stage_dataset.as_ref()?;
        let (_, count, total_bytes) = ds.selected_downloads();
        if count == 0 {
            return None;
        }
        let dest = self.effective_dest_display(ds.custom_folder.as_deref(), cx);

        Some(
            div()
                .flex_none()
                .min_h(px(54.))
                .px(px(14.))
                .py(px(8.))
                .rounded(px(12.))
                .border_1()
                .border_color(theme::outline())
                .bg(theme::sunken())
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(10.))
                        .text_size(px(13.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .child(tr!("已选", "已選", "Selected"))
                                .child(
                                    div()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(theme::accent())
                                        .child(count.to_string()),
                                )
                                .child(tr!("项", "項", "items")),
                        )
                        .when(total_bytes > 0, |row| {
                            row.child(
                                widgets::mono(div())
                                    .text_color(theme::ink_3())
                                    .child(format::bytes(total_bytes)),
                            )
                        })
                        .child(
                            widgets::mono(
                                div()
                                    .id("places-dock-dest")
                                    .max_w(px(260.))
                                    .px(px(9.))
                                    .py(px(4.))
                                    .rounded(px(KEY_RADIUS))
                                    .border_1()
                                    .border_color(theme::rule())
                                    .bg(theme::wash())
                                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                    .text_size(px(12.))
                                    .text_color(theme::ink_2())
                                    .truncate()
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.pick_dataset_folder(
                                            DatasetHost::PlacesStage,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(dest),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            Button::new(
                                "places-dock-select-all",
                                tr!("全选 / 取消", "全選 / 取消", "Toggle all"),
                                Kind::Text,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(d) = &mut this.stage_dataset {
                                    d.toggle_select_all_visible();
                                    cx.notify();
                                }
                            })),
                        )
                        .child(
                            Button::new(
                                "places-dock-enqueue",
                                tr!("加入队列", "加入佇列", "Add to queue"),
                                Kind::Primary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.enqueue_selected_from_dataset(
                                        DatasetHost::PlacesStage,
                                        false,
                                        window,
                                        cx,
                                    );
                                },
                            )),
                        ),
                ),
        )
    }
}

struct StorageFolderRenderCtx<'a> {
    host: DatasetHost,
    narrow: bool,
    ds: &'a DatasetState,
    root: &'a str,
    root_name: &'a str,
    root_kind: StorageRootKind,
    entries: &'a [StorageEntry],
    next_cursor: Option<&'a str>,
    loading_more: bool,
    sort_field: StorageSortField,
    sort_asc: bool,
    view_mode: StorageViewMode,
    checked_paths: &'a BTreeSet<String>,
    filter_input: &'a Entity<InputState>,
    done_names: &'a BTreeSet<String>,
}

struct GenericPageRenderCtx<'a> {
    host: DatasetHost,
    narrow: bool,
    ds: &'a DatasetState,
    page: &'a GenericPage,
    next_cursor: Option<&'a str>,
    loading_more: bool,
    collapsed_sections: &'a BTreeSet<usize>,
    checked_ids: &'a BTreeSet<String>,
    filter_input: &'a Entity<InputState>,
    done_names: &'a BTreeSet<String>,
}

struct GenericRowsRenderCtx<'a> {
    host: DatasetHost,
    narrow: bool,
    ds: &'a DatasetState,
    columns: &'a [AttrKey],
    items: &'a [&'a GenericItem],
    allow_multi_check: bool,
    checked_ids: &'a BTreeSet<String>,
    ordered_download_ids: &'a [String],
    done_names: &'a BTreeSet<String>,
}

struct GenericGridRenderCtx<'a> {
    host: DatasetHost,
    ds: &'a DatasetState,
    items: &'a [&'a GenericItem],
    allow_multi_check: bool,
    checked_ids: &'a BTreeSet<String>,
    ordered_download_ids: &'a [String],
}

struct DownloadBatchRenderCtx<'a> {
    host: DatasetHost,
    narrow: bool,
    ds: &'a DatasetState,
    title: &'a str,
    subtitle: Option<&'a str>,
    items: &'a [ContractDownloadItem],
    checked_indices: &'a BTreeSet<usize>,
}

/// 筛选胶囊按钮（对齐设计稿 `.fc`）。
fn filter_pill(
    id: SharedString,
    label: impl Into<SharedString>,
    count: Option<u64>,
    on: bool,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> gpui_kit::Stateful<Div> {
    div()
        .id(id)
        .h(px(30.))
        .px(px(10.))
        .rounded(px(8.))
        .border_1()
        .border_color(if on {
            theme::alpha(theme::accent(), 0.52)
        } else {
            theme::outline()
        })
        .bg(if on {
            theme::alpha(theme::accent(), 0.14)
        } else {
            theme::wash()
        })
        .hover(|s| s.bg(theme::hover()))
        .flex()
        .items_center()
        .gap(px(5.))
        .text_size(px(12.))
        .text_color(if on { theme::ink() } else { theme::ink_2() })
        .cursor_pointer()
        .on_click(on_click)
        .child(label.into())
        .when_some(count, |p, n| {
            p.child(
                widgets::mono(div())
                    .text_size(px(11.))
                    .text_color(if on { theme::accent() } else { theme::ink_3() })
                    .child(n.to_string()),
            )
        })
}

fn render_inline_filter_box(
    filter_input: &Entity<InputState>,
    has_query: bool,
    host: DatasetHost,
    cx: &Context<PlacesState>,
) -> Div {
    div()
        .w(px(220.))
        .min_w(px(140.))
        .h(px(30.))
        .px(px(9.))
        .rounded(px(CONTROL_RADIUS - 1.))
        .border_1()
        .border_color(theme::outline())
        .bg(theme::sunken())
        .flex()
        .items_center()
        .gap(px(7.))
        .child(
            Icon::new(IconName::Search)
                .size(px(13.))
                .text_color(theme::ink_3()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(12.5))
                .child(Input::new(filter_input).appearance(false)),
        )
        .when(has_query, |box_el| {
            box_el.child(
                div()
                    .id(SharedString::from(format!("clear-dataset-filter-{host:?}")))
                    .px(px(4.))
                    .rounded(px(4.))
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.clear_dataset_filter(host, window, cx);
                    }))
                    .child("×"),
            )
        })
}

fn render_empty_hint(text: &'static str) -> AnyElement {
    div()
        .min_h(px(160.))
        .flex()
        .items_center()
        .justify_center()
        .px(px(18.))
        .text_size(px(13.))
        .text_color(theme::ink_3())
        .child(text)
        .into_any_element()
}
