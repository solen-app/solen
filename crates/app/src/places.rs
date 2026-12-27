//! 协议第 3 版功能区聚合、位置侧栏、统一粘贴解析、游标分批下载与受控图片代理的领域类型（无 GUI 依赖）。

use std::collections::BTreeMap;

use solen_plugin::{
    ContainerRef, ContractDownloadItem, GenericPage, StorageListOutput, Translations,
    VideoContainerRef,
};

use crate::TaskId;
use crate::plugins::PluginAccountState;

/// 顶层功能区能力汇总（主导航分段切换器由主程序常驻呈现，不依赖已安装契约插件数量）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceCapabilities {
    /// 至少存在一个已安装、启用且正常的 `provides.video` 插件。
    pub has_video: bool,
    /// 至少存在一个已安装、启用且正常的 `provides.storage` 或带账户列表 `provides.generic` 插件。
    pub has_places: bool,
    /// 至少存在一个已启用且声明了搜索能力的契约插件。
    pub has_search: bool,
    /// 标题栏是否显示「下载 · 浏览」（含可选「影视」）主导航分段切换器（主程序常驻为 `true`）。
    pub show_section_switcher: bool,
}

impl Default for WorkspaceCapabilities {
    fn default() -> Self {
        Self {
            has_video: false,
            has_places: false,
            has_search: false,
            show_section_switcher: true,
        }
    }
}

/// 位置持久化目标的契约类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceTargetKind {
    Storage,
    Generic,
}

impl PlaceTargetKind {
    pub fn code(self) -> &'static str {
        match self {
            PlaceTargetKind::Storage => "storage",
            PlaceTargetKind::Generic => "generic",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "storage" => Some(PlaceTargetKind::Storage),
            "generic" => Some(PlaceTargetKind::Generic),
            _ => None,
        }
    }
}

/// 位置条目的图标语义种类。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PlaceIconKind {
    #[default]
    Folder,
    Chat,
    Group,
    Topic,
    List,
    Repo,
    Generic,
}

impl PlaceIconKind {
    pub fn code(self) -> &'static str {
        match self {
            PlaceIconKind::Folder => "folder",
            PlaceIconKind::Chat => "chat",
            PlaceIconKind::Group => "group",
            PlaceIconKind::Topic => "topic",
            PlaceIconKind::List => "list",
            PlaceIconKind::Repo => "repo",
            PlaceIconKind::Generic => "generic",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "folder" => Some(PlaceIconKind::Folder),
            "chat" => Some(PlaceIconKind::Chat),
            "group" => Some(PlaceIconKind::Group),
            "topic" => Some(PlaceIconKind::Topic),
            "list" => Some(PlaceIconKind::List),
            "repo" => Some(PlaceIconKind::Repo),
            "generic" => Some(PlaceIconKind::Generic),
            _ => None,
        }
    }
}

/// 位置左栏「常用（Pinned Places）」的一条已持久化固定位置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedPlace {
    pub id: i64,
    pub plugin_id: String,
    pub account_id: Option<String>,
    pub target_kind: PlaceTargetKind,
    /// `storage` 必填根节点编号；`generic` 恒为 `None`。
    pub root: Option<String>,
    /// `storage` 为目录路径，`generic` 为目标 `target`。
    pub path_or_target: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub icon_kind: PlaceIconKind,
    pub sort_order: i64,
    pub created_at: i64,
}

/// 新建或更新一条「常用」位置的入参。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPinnedPlace {
    pub plugin_id: String,
    pub account_id: Option<String>,
    pub target_kind: PlaceTargetKind,
    pub root: Option<String>,
    pub path_or_target: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub icon_kind: PlaceIconKind,
}

/// 位置左栏「最近打开（Recent Places）」的一条非账户临时打开记录（超过 7 天自动清理）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentPlace {
    pub id: i64,
    pub plugin_id: String,
    pub target_kind: PlaceTargetKind,
    pub root: Option<String>,
    pub path_or_target: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub icon_kind: PlaceIconKind,
    pub opened_at: i64,
}

/// 记录一条「最近打开」位置的入参（重复打开同目标自动刷新时间戳）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRecentPlace {
    pub plugin_id: String,
    pub target_kind: PlaceTargetKind,
    pub root: Option<String>,
    pub path_or_target: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub icon_kind: PlaceIconKind,
}

/// 位置左栏账户行下关联的 `generic.lists` 入口摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceAccountListEntry {
    pub id: String,
    pub title: String,
    pub title_i18n: Translations,
    pub requires_account: bool,
}

/// 位置左栏「账户」组中的单行记录（同一插件多个已登录账号各占一行，绝不展开目录或对话树）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceAccountRow {
    pub plugin_id: String,
    pub plugin_name: String,
    pub plugin_name_i18n: Translations,
    pub account_id: Option<String>,
    pub account_name: Option<String>,
    pub account_handle: Option<String>,
    pub account_state: Option<PluginAccountState>,
    pub has_storage: bool,
    pub generic_lists: Vec<PlaceAccountListEntry>,
}

/// 位置功能区左栏三组完整聚合快照（常用 / 账户 / 最近打开）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlacesSidebar {
    pub pinned: Vec<PinnedPlace>,
    pub accounts: Vec<PlaceAccountRow>,
    pub recent: Vec<RecentPlace>,
}

/// 多插件同时认领同一 URL 时的单条候选插件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteClaimCandidate {
    pub plugin_id: String,
    pub plugin_name: String,
    pub plugin_name_i18n: Translations,
    pub protocol: u32,
    pub has_provides: bool,
}

/// 容器引用打开时宿主预加载的第一层预览数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerPreview {
    Storage(StorageListOutput),
    Generic(Box<GenericPage>),
    Video(VideoContainerRef),
    /// 加载首层失败时返回结构化原因（如需要登录或网络故障），仍保持容器语义而不回落为假下载任务。
    Error {
        message: String,
        account_required: bool,
    },
}

/// 统一 URL / 粘贴解析结论（供 `⌘K` 浮层与下载页输入框/拖拽/剪贴板共用）。
#[derive(Debug, Clone, PartialEq)]
pub enum PasteResolution {
    /// 无插件认领，回退「按普通链接下载」。
    PlainUrl { url: String },
    /// 命中 DRM 拒绝规则。
    Drm { url: String, plugin_id: String },
    /// 多个插件同时认领同一 URL，列出全部候选认领行并附「按普通链接下载」兜底。
    Ambiguous {
        url: String,
        candidates: Vec<PasteClaimCandidate>,
        allow_plain_download: bool,
    },
    /// 单文件无歧义下载项，可直接入队。
    DirectDownload {
        url: String,
        plugin_id: String,
        account_id: Option<String>,
        item: ContractDownloadItem,
    },
    /// 多文件下载项列表。
    DownloadBatch {
        url: String,
        plugin_id: String,
        account_id: Option<String>,
        items: Vec<ContractDownloadItem>,
    },
    /// 指向存储目录、通用列表或影视作品的容器引用（附首层预览数据，绝不误塞入下载队列）。
    OpenContainer {
        url: String,
        plugin_id: String,
        account_id: Option<String>,
        container: ContainerRef,
        preview: Box<ContainerPreview>,
    },
    /// 由协议第 1 / 2 版（未声明 `provides.claims` / `claims.resolve_url`）插件认领，沿用原解析流程。
    LegacyPlugin { url: String, plugin_id: String },
}

/// 整文件夹 / 筛选结果两阶段游标分批下载的数据来源。
#[derive(Debug, Clone, PartialEq)]
pub enum BulkDownloadSource {
    StorageFolder {
        plugin_id: String,
        account_id: Option<String>,
        root: String,
        path: String,
    },
    GenericTarget {
        plugin_id: String,
        account_id: Option<String>,
        target: String,
        query: solen_plugin::GenericListQuery,
    },
    GenericSearch {
        plugin_id: String,
        account_id: Option<String>,
        q: String,
        filters: BTreeMap<String, serde_json::Value>,
    },
}

/// 阶段一统计完成后返回给用户确认的摘要（对应「共 N 个文件 · 约 X GB」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkDownloadSummary {
    pub plan_id: String,
    pub source_title: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub has_unknown_sizes: bool,
    pub truncated_by_limit: bool,
}

/// 阶段二确认后分批入队的执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkDownloadResult {
    pub plan_id: String,
    pub task_ids: Vec<TaskId>,
    pub enqueued_count: usize,
    pub cancelled: bool,
}

/// 宿主受控代理拉取的图片内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxiedImage {
    pub bytes: Vec<u8>,
    pub content_type: String,
    pub from_cache: bool,
}

/// 从位置、通用列表或粘贴解析直接/批量入队的单条契约下载项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceDownloadItem {
    /// 存储源中的文件（由服务层在入队前调用 `storage.resolve`，私有请求头仅驻留内存）。
    StorageFile {
        root: String,
        path: String,
        name: String,
    },
    /// 已知直链的契约下载项（自动剥离敏感头入内存，并保留期望校验值与建议文件名）。
    Direct {
        title: Option<String>,
        url: String,
        headers: Vec<(String, String)>,
        expected_checksum: Option<String>,
    },
}
