//! `⌘K` 统一粘贴解析与跨源搜索模态浮层。
//!
//! 遵循 `plugin-contracts.md` 第 2.1 与第 3.2 节：
//! - **搜索**：默认范围跟随打开时所在的功能区（在「位置」中默认搜位置与账户内容，在「下载」中默认搜全部已启用来源），
//!   支持 `Tab` / `Shift+Tab` 切换范围页签并显示各范围结果数，`↑↓` 选择、`Enter` 打开目标并同步切换顶层功能区。
//! - **粘贴解析**：输入 `http://` 或 `https://` 网址时统一调用服务层 `inspect_paste`；
//!   容器引用（`storage` / `generic`）直接在浮层内挂载与「位置」完全同源的 `render_dataset_surface`，
//!   底部结算栏提供「在位置中打开」与「加入队列 ⌘↵」；多插件重叠认领逐行展示候选插件并附「按普通链接下载」兜底。

use std::collections::BTreeSet;

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, Entity, FontWeight, InteractiveElement as _, IntoElement as _,
    MouseButton, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window, div, px,
};
use solen_app::plugin::{
    ContractDownloadItem, GenericItem, GenericItemOpen, ImageAspect, StorageRootKind, VideoWork,
};
use solen_app::{
    IsolatedFavorite, MergedTorrentItem, MergedVideoWork, PasteClaimCandidate, PasteResolution,
    PinnedPlace, PlaceAccountRow, PlaceDownloadItem, RecentPlace, SearchHistoryItem,
    SourceQueryState, SourceQueryStatus, TorrentSourceHit, WorkSourceRef,
};

use super::attr::{extract_attr_size, file_ext_badge, summarize_header_attrs};
use super::dataset::{DatasetHost, FocusedRowAction, generic_item_to_download, render_badge};
use super::image_cache::{render_artwork, render_glyph};
use super::{DirectSingleReq, PlacesEvent, PlacesState, StandaloneGenericReq, StorageDirNav};
use crate::widgets::{
    self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, KEY_RADIUS, Kind, Size, Toward,
};
use crate::{format, theme};

/// `⌘K` 面板最大宽度与距顶距离（对齐设计稿 `.k { width: 960px; top: 66px }`）。
const CMDK_MAX_WIDTH: f32 = 960.;
const CMDK_TOP_OFFSET: f32 = 62.;

/// 搜索范围页签。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmdKScope {
    All,
    Video,
    Torrent,
    Places,
    Other,
}

impl CmdKScope {
    pub fn label(self) -> &'static str {
        match self {
            CmdKScope::All => tr!("全部", "全部", "All"),
            CmdKScope::Video => tr!("影视作品", "影視作品", "Video"),
            CmdKScope::Torrent => tr!("磁力种子", "磁力種子", "Torrents"),
            CmdKScope::Places => tr!("位置与已存", "位置與已存", "Places"),
            CmdKScope::Other => tr!("在线仓库", "線上倉庫", "Sources"),
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            CmdKScope::All => "all",
            CmdKScope::Video => "video",
            CmdKScope::Torrent => "torrent",
            CmdKScope::Places => "places",
            CmdKScope::Other => "other",
        }
    }
}

/// 跨源搜索时单个失败来源的结构化报错摘要（向用户如实展示原因并提供一键直达登录/配置入口）。
#[derive(Debug, Clone)]
pub struct FailedSearchSource {
    pub plugin_id: String,
    pub plugin_name: String,
    pub message: String,
    pub can_login: bool,
}

/// 粘贴 URL 解析在 `⌘K` 内的实时状态。
#[derive(Debug, Clone)]
pub enum CmdKPasteState {
    Inspecting {
        url: String,
    },
    Resolved {
        resolution: Box<PasteResolution>,
        focused_candidate: usize,
    },
    Failed {
        url: String,
        message: String,
    },
}

/// 统一搜索结果中的单条命中项。
#[derive(Debug, Clone)]
pub enum CmdKSearchHit {
    Pinned(PinnedPlace),
    Account(PlaceAccountRow),
    Recent(RecentPlace),
    StageStorageDir {
        plugin_name: String,
        root: String,
        root_name: String,
        root_kind: StorageRootKind,
        path: String,
        name: String,
    },
    StageStorageFile {
        plugin_id: String,
        plugin_name: String,
        account_id: Option<String>,
        root: String,
        path: String,
        name: String,
        size: Option<u64>,
    },
    RemoteGeneric {
        plugin_id: String,
        plugin_name: String,
        account_id: Option<String>,
        item: GenericItem,
    },
    RemoteVideo(Box<MergedVideoWork>),
    RemoteTorrent(Box<MergedTorrentItem>),
}

impl CmdKSearchHit {
    pub fn is_places_hit(&self) -> bool {
        matches!(
            self,
            CmdKSearchHit::Pinned(_)
                | CmdKSearchHit::Account(_)
                | CmdKSearchHit::Recent(_)
                | CmdKSearchHit::StageStorageDir { .. }
                | CmdKSearchHit::StageStorageFile { .. }
        )
    }

    pub fn is_video_hit(&self) -> bool {
        matches!(self, CmdKSearchHit::RemoteVideo(_))
    }

    pub fn is_torrent_hit(&self) -> bool {
        matches!(self, CmdKSearchHit::RemoteTorrent(_))
    }
}

/// `⌘K` 粘贴单条视频/流媒体链接时的零写库选轨预览状态。
pub enum CmdKVodState {
    Probing { seq: u64, _task: Task<()> },
    Ready(Box<CmdKVodPicker>),
    FallbackToStage,
}

/// `⌘K` 浮层内嵌的统一视频选轨控制器状态。
pub struct CmdKVodPicker {
    pub seq: u64,
    pub preview: solen_app::PasteVideoPreview,
    pub picks: crate::stage::Picks,
    pub name_input: Entity<InputState>,
    pub clip_start_input: Entity<InputState>,
    pub clip_end_input: Entity<InputState>,
    pub custom_name: Option<String>,
    pub initial_stem: Option<String>,
    pub suffix: String,
    pub user_expanded: bool,
    pub output_result: Option<Result<solen_app::OutputPreview, String>>,
    pub free_space: Option<Result<u64, String>>,
    pub check_task: Option<Task<()>>,
    pub submitting: bool,
    pub _subs: Vec<Subscription>,
}

impl CmdKVodPicker {
    pub fn ready(&self) -> bool {
        matches!(self.output_result, Some(Ok(_)))
            && matches!(self.free_space, Some(Ok(_)))
            && self.picks.clip_validation(&self.preview.offer).is_ok()
            && !self.picks.requires_manual_audio_choice(&self.preview.offer)
    }
}

/// `⌘K` 浮层的状态容器。
pub struct CmdKState {
    pub open: bool,
    pub input: Entity<InputState>,
    pub filter_input: Entity<InputState>,
    pub query: String,
    pub scope: CmdKScope,
    pub paste: Option<CmdKPasteState>,
    pub remote_hits: Vec<CmdKSearchHit>,
    pub video_raw_hits: Vec<(WorkSourceRef, VideoWork)>,
    pub torrent_raw_hits: Vec<(TorrentSourceHit, solen_app::plugin::TorrentSearchItem)>,
    pub merged_videos: Vec<MergedVideoWork>,
    pub merged_torrents: Vec<MergedTorrentItem>,
    pub stream_statuses: Vec<SourceQueryStatus>,
    pub stream_running: bool,
    pub stream_cancel: Option<solen_app::CancellationToken>,
    pub search_history_enabled: bool,
    pub search_history: Vec<SearchHistoryItem>,
    pub isolated_favorites: Vec<IsolatedFavorite>,
    pub search_total_sources: usize,
    pub search_done_sources: usize,
    pub failed_sources: Vec<FailedSearchSource>,
    pub focused_hit: usize,
    pub inspect_seq: u64,
    pub search_seq: u64,
}

/// 判断输入是否为单条 `http://` 或 `https://` 网址（不含换行或空白）。
pub fn parse_single_http_url(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let lower_prefix = trimmed.get(..8).unwrap_or(trimmed).to_ascii_lowercase();
    if lower_prefix.starts_with("https://") || lower_prefix.starts_with("http://") {
        let rest = trimmed.split_once("://").map_or("", |(_, tail)| tail);
        if !rest.is_empty() && rest.contains('.')
            || rest.starts_with("localhost")
            || rest.starts_with("127.")
            || rest.starts_with('[')
        {
            return Some(trimmed);
        }
    }
    None
}

impl PlacesState {
    /// 渲染 `⌘K` 模态遮罩与主面板（未打开时返回 `None`）。
    pub fn render_cmdk_overlay(
        &mut self,
        width: f32,
        height: f32,
        narrow: bool,
        done_names: &BTreeSet<String>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.cmdk.open {
            return None;
        }

        let panel_w = CMDK_MAX_WIDTH.min((width - 28.).max(320.));
        let max_panel_h = (height - CMDK_TOP_OFFSET - 24.).max(260.);
        let is_url = parse_single_http_url(&self.cmdk.query).is_some();
        let claimed_badge = self.cmdk_claimed_plugin_badge();

        // 1. 顶部输入栏（.ki）
        let query_non_empty = !self.cmdk.query.is_empty();
        let input_entity = self.cmdk.input.clone();
        let input_bar = div()
            .h(px(56.))
            .px(px(18.))
            .border_b_1()
            .border_color(theme::rule())
            .flex_none()
            .flex()
            .items_center()
            .gap(px(12.))
            .child(
                Icon::new(if is_url {
                    IconName::Link
                } else {
                    IconName::Search
                })
                .size(px(16.))
                .text_color(if is_url {
                    theme::accent()
                } else {
                    theme::ink_3()
                }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(if is_url { 13.5 } else { 15. }))
                    .map(|el| if is_url { widgets::mono(el) } else { el })
                    .child(Input::new(&input_entity).appearance(false)),
            )
            .when_some(claimed_badge, |bar, badge| {
                bar.child(
                    div()
                        .px(px(9.))
                        .py(px(3.))
                        .rounded(px(7.))
                        .border_1()
                        .border_color(theme::alpha(theme::accent(), 0.45))
                        .bg(theme::alpha(theme::accent(), 0.13))
                        .flex_none()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::accent())
                        .child(badge),
                )
            })
            .when(query_non_empty, |bar| {
                bar.child(
                    div()
                        .id("cmdk-clear-input")
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(px(5.))
                        .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                        .text_size(px(13.))
                        .text_color(theme::ink_3())
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_cmdk_query(window, cx);
                        }))
                        .child("×"),
                )
            })
            .child(
                div()
                    .id("cmdk-esc-close")
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_cmdk(window, cx);
                    }))
                    .child(widgets::kbd("Esc")),
            );

        // 2. 主体与底栏（粘贴解析模式 vs 搜索/速跳模式）
        let (meta_bar, body_el, footer_el) = if self.cmdk.paste.is_some() {
            self.render_cmdk_paste_content(narrow, done_names, cx)
        } else {
            self.render_cmdk_search_content(cx)
        };

        let panel = div()
            .id("cmdk-panel")
            .occlude()
            .key_context("CmdK")
            .w(px(panel_w))
            .max_h(px(max_panel_h))
            .rounded(px(CONTAINER_RADIUS + 2.))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::bg())
            .overflow_hidden()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(input_bar)
            .when_some(meta_bar, |p, m| p.child(m))
            .child(body_el)
            .when_some(footer_el, |p, f| p.child(f));

        Some(
            div()
                .id("cmdk-scrim")
                .occlude()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .pt(px(CMDK_TOP_OFFSET))
                .px(px(14.))
                .pb(px(18.))
                .bg(theme::alpha(gpui_kit::black(), 0.72))
                .flex()
                .flex_col()
                .items_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        this.close_cmdk(window, cx);
                    }),
                )
                .child(panel)
                .into_any_element(),
        )
    }

    fn cmdk_claimed_plugin_badge(&self) -> Option<String> {
        let Some(CmdKPasteState::Resolved { resolution, .. }) = &self.cmdk.paste else {
            return None;
        };
        let plugin_id = match resolution.as_ref() {
            PasteResolution::DirectDownload { plugin_id, .. }
            | PasteResolution::DownloadBatch { plugin_id, .. }
            | PasteResolution::OpenContainer { plugin_id, .. }
            | PasteResolution::LegacyPlugin { plugin_id, .. } => plugin_id,
            _ => return None,
        };
        let name = self.plugin_display_name(plugin_id);
        Some(tr_format!("由 {name} 解析", "由 {name} 解析", "Via {name}"))
    }

    fn render_cmdk_paste_content(
        &mut self,
        narrow: bool,
        done_names: &BTreeSet<String>,
        cx: &mut Context<Self>,
    ) -> (Option<Div>, AnyElement, Option<Div>) {
        let Some(paste_state) = self.cmdk.paste.clone() else {
            return (None, div().into_any_element(), None);
        };

        match paste_state {
            CmdKPasteState::Inspecting { url } => {
                let plain_url = url.clone();
                let body = div()
                    .p(px(22.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(theme::ink_3())
                            .child(tr!(
                                "正在识别网址与容器结构…",
                                "正在識別網址與容器結構…",
                                "Inspecting URL…"
                            )),
                    )
                    .child(
                        Button::new(
                            "cmdk-inspecting-plain",
                            tr!(
                                "直接按普通链接下载",
                                "直接按一般連結下載",
                                "Download as plain URL"
                            ),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.submit_plain_from_cmdk(plain_url.clone(), None, window, cx);
                            },
                        )),
                    )
                    .into_any_element();
                (None, body, None)
            }
            CmdKPasteState::Failed { url, message } => {
                let plain_url = url.clone();
                let retry_url = url;
                let body = div()
                    .p(px(18.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(widgets::error_text(message))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                Button::new(
                                    "cmdk-paste-retry",
                                    tr!("重新识别", "重新識別", "Retry"),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.trigger_cmdk_inspect(
                                            retry_url.clone(),
                                            None,
                                            window,
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                Button::new(
                                    "cmdk-paste-fallback-plain",
                                    tr!(
                                        "按普通链接下载",
                                        "按一般連結下載",
                                        "Download as plain URL"
                                    ),
                                    Kind::Primary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.submit_plain_from_cmdk(
                                            plain_url.clone(),
                                            None,
                                            window,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    )
                    .into_any_element();
                (None, body, None)
            }
            CmdKPasteState::Resolved {
                resolution,
                focused_candidate,
            } => match *resolution {
                PasteResolution::OpenContainer { url, .. } => {
                    let can_open_places = self.capabilities.has_places;
                    self.render_cmdk_dataset_preview(url, can_open_places, narrow, done_names, cx)
                }
                PasteResolution::DownloadBatch { url, .. } => {
                    self.render_cmdk_dataset_preview(url, false, narrow, done_names, cx)
                }
                PasteResolution::DirectDownload {
                    url,
                    plugin_id,
                    account_id,
                    item,
                } => self.render_cmdk_direct_item(url, plugin_id, account_id, item, cx),
                PasteResolution::Ambiguous {
                    url,
                    candidates,
                    allow_plain_download,
                } => self.render_cmdk_ambiguous(
                    url,
                    candidates,
                    allow_plain_download,
                    focused_candidate,
                    cx,
                ),
                PasteResolution::LegacyPlugin { url, plugin_id } => {
                    self.render_cmdk_legacy_or_plain(url, Some(plugin_id), cx)
                }
                PasteResolution::PlainUrl { url } => {
                    self.render_cmdk_legacy_or_plain(url, None, cx)
                }
                PasteResolution::Drm { plugin_id, .. } => {
                    let pname = self.plugin_display_name(&plugin_id);
                    let body = div()
                        .p(px(20.))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::warn())
                                .child(tr!(
                                    "不支持受 DRM 保护的内容",
                                    "不支援受 DRM 保護的內容",
                                    "DRM-protected content is not supported"
                                )),
                        )
                        .child(div().text_size(px(12.5)).text_color(theme::ink_2()).child(
                            tr_format!(
                                "{pname} 检测到该链接受数字版权加密保护，无法解析或下载。",
                                "{pname} 偵測到該連結受數位版權加密保護，無法解析或下載。",
                                "{pname} reported DRM protection on this URL."
                            ),
                        ))
                        .into_any_element();
                    (None, body, None)
                }
            },
        }
    }

    /// 在 `⌘K` 浮层中直接复用 `render_dataset_surface` 展示容器首层（GitHub / Hugging Face / WebDAV / Telegram）或多文件批次。
    fn render_cmdk_dataset_preview(
        &mut self,
        raw_url: String,
        can_open_in_places: bool,
        narrow: bool,
        done_names: &BTreeSet<String>,
        cx: &mut Context<Self>,
    ) -> (Option<Div>, AnyElement, Option<Div>) {
        let filter_input = self.cmdk.filter_input.clone();
        let surface = self.render_dataset_surface(
            DatasetHost::CmdKPreview,
            narrow,
            &filter_input,
            done_names,
            cx,
        );

        let (selected_items, selected_count, total_bytes) = self
            .cmdk_dataset
            .as_ref()
            .map_or_else(|| (Vec::new(), 0, 0), |ds| ds.selected_downloads());
        let custom_folder = self
            .cmdk_dataset
            .as_ref()
            .and_then(|ds| ds.custom_folder.clone());
        let dest = self.effective_dest_display(custom_folder.as_deref(), cx);
        let focused_dl = self
            .cmdk_dataset
            .as_ref()
            .and_then(|ds| ds.current_focused_action())
            .is_some_and(|act| matches!(act, FocusedRowAction::DownloadSingle { .. }));
        let bulk_action = self
            .cmdk_dataset
            .as_ref()
            .and_then(|ds| ds.bulk_download_action());
        let can_confirm = !selected_items.is_empty() || focused_dl || bulk_action.is_some();

        let summary_text = if selected_count > 0 {
            if total_bytes > 0 {
                let sz = format::bytes(total_bytes);
                tr_format!(
                    "已选 {selected_count} 项 · {sz}",
                    "已選 {selected_count} 項 · {sz}",
                    "{selected_count} selected · {sz}"
                )
            } else {
                tr_format!(
                    "已选 {selected_count} 项",
                    "已選 {selected_count} 項",
                    "{selected_count} selected"
                )
            }
        } else {
            tr!(
                "勾选文件加入队列",
                "勾選檔案加入佇列",
                "Select files to enqueue"
            )
            .to_owned()
        };

        let plain_url = raw_url;
        let mod_hint = if cfg!(target_os = "macos") {
            "⌘↵"
        } else {
            "Ctrl+↵"
        };

        let body = div()
            .min_h_0()
            .max_h(px(520.))
            .p(px(16.))
            .flex()
            .flex_col()
            .child(surface)
            .overflow_y_scrollbar()
            .id("cmdk-dataset-scroll")
            .into_any_element();

        let footer = div()
            .px(px(16.))
            .py(px(10.))
            .border_t_1()
            .border_color(theme::rule())
            .bg(theme::sunken())
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(12.))
                    .child(
                        div()
                            .flex_none()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if selected_count > 0 {
                                theme::ink()
                            } else {
                                theme::ink_3()
                            })
                            .child(summary_text),
                    )
                    .child(div().text_color(theme::ink_3()).child("·"))
                    .child(
                        widgets::mono(
                            div()
                                .id("cmdk-pick-dest")
                                .max_w(px(210.))
                                .px(px(7.))
                                .py(px(3.))
                                .rounded(px(KEY_RADIUS))
                                .border_1()
                                .border_color(theme::rule())
                                .bg(theme::wash())
                                .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                .truncate()
                                .text_color(theme::ink_2())
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.pick_dataset_folder(DatasetHost::CmdKPreview, window, cx);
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
                            "cmdk-container-as-plain",
                            tr!("按普通链接下载", "按一般連結下載", "Plain URL"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.submit_plain_from_cmdk(plain_url.clone(), None, window, cx);
                            },
                        )),
                    )
                    .when(can_open_in_places, |row| {
                        row.child(
                            Button::new(
                                "cmdk-open-in-places",
                                tr!("在浏览中打开", "在瀏覽中開啟", "Open in Browse"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.open_cmdk_container_in_places(window, cx);
                                },
                            )),
                        )
                    })
                    .child(
                        Button::new(
                            "cmdk-confirm-enqueue",
                            tr_format!(
                                "加入队列 {mod_hint}",
                                "加入佇列 {mod_hint}",
                                "Add to queue {mod_hint}"
                            ),
                            Kind::Primary,
                        )
                        .size(Size::Small)
                        .disabled(!can_confirm)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.confirm_cmdk_primary(true, window, cx);
                        })),
                    ),
            );

        (None, body, Some(footer))
    }

    fn render_cmdk_direct_item(
        &self,
        raw_url: String,
        plugin_id: String,
        account_id: Option<String>,
        item: ContractDownloadItem,
        cx: &Context<Self>,
    ) -> (Option<Div>, AnyElement, Option<Div>) {
        let title = item.title.clone().unwrap_or_else(|| raw_url.clone());
        let pname = self.plugin_display_name(&plugin_id);
        let size_str = item.size.map(format::bytes);
        let has_checksum = item.expected_checksum.is_some();
        let dest = self.effective_dest_display(None, cx);

        let dl_req = DirectSingleReq {
            plugin_id: Some(plugin_id),
            account_id,
            item: PlaceDownloadItem::Direct {
                title: item.title,
                url: item.url,
                headers: item.headers,
                expected_checksum: item.expected_checksum,
            },
            display_name: title.clone(),
            size: item.size,
            close_cmdk: true,
        };
        let dl_req_row = dl_req.clone();
        let plain_url = raw_url;

        let card = widgets::lit(
            div()
                .id("cmdk-direct-row")
                .p(px(12.))
                .rounded(px(CONTROL_RADIUS))
                .flex()
                .items_center()
                .gap(px(12.))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.enqueue_direct_single(dl_req_row.clone(), window, cx);
                }))
                .child(
                    widgets::mono(div())
                        .w(px(36.))
                        .h(px(36.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(theme::outline())
                        .bg(theme::wash())
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(9.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::ink())
                        .child(file_ext_badge(&title)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .min_w_0()
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(title),
                                )
                                .when(has_checksum, |r| {
                                    r.child(render_badge(
                                        tr!("带校验摘要", "附校驗摘要", "Checksum"),
                                        true,
                                    ))
                                }),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::ink_3())
                                .child(match size_str {
                                    Some(sz) => format!("{pname} · {sz} · {dest}"),
                                    None => format!("{pname} · {dest}"),
                                }),
                        ),
                )
                .child(widgets::kbd("↵")),
            Toward::Right,
            theme::accent(),
        );

        let body = div().p(px(14.)).child(card).into_any_element();
        let footer = div()
            .px(px(16.))
            .py(px(10.))
            .border_t_1()
            .border_color(theme::rule())
            .bg(theme::sunken())
            .flex()
            .items_center()
            .justify_between()
            .child(
                Button::new(
                    "cmdk-direct-plain",
                    tr!("按普通链接下载", "按一般連結下載", "Download as plain URL"),
                    Kind::Text,
                )
                .size(Size::Small)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.submit_plain_from_cmdk(plain_url.clone(), None, window, cx);
                })),
            )
            .child(
                Button::new(
                    "cmdk-direct-enqueue",
                    tr!("加入队列 ↵", "加入佇列 ↵", "Add to queue ↵"),
                    Kind::Primary,
                )
                .size(Size::Small)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.enqueue_direct_single(dl_req.clone(), window, cx);
                })),
            );
        (None, body, Some(footer))
    }

    fn render_cmdk_ambiguous(
        &self,
        url: String,
        candidates: Vec<PasteClaimCandidate>,
        allow_plain_download: bool,
        focused_idx: usize,
        cx: &Context<Self>,
    ) -> (Option<Div>, AnyElement, Option<Div>) {
        let total = candidates.len() + usize::from(allow_plain_download);
        let clamped_focus = focused_idx.min(total.saturating_sub(1));

        let meta = div()
            .px(px(16.))
            .py(px(8.))
            .border_b_1()
            .border_color(theme::rule())
            .text_size(px(12.))
            .text_color(theme::ink_3())
            .child(tr!(
                "多个插件同时支持该网址，请选择解析方式：",
                "多個外掛同時支援該網址，請選擇解析方式：",
                "Multiple plugins match this URL. Choose how to handle it:"
            ));

        let mut rows: Vec<AnyElement> = Vec::with_capacity(total);
        for (idx, cand) in candidates.iter().enumerate() {
            let on = idx == clamped_focus;
            let pid = cand.plugin_id.clone();
            let pname = crate::i18n::plugin(&cand.plugin_name, &cand.plugin_name_i18n).to_owned();
            let has_provides = cand.has_provides;
            let u = url.clone();
            let row = div()
                .id(SharedString::from(format!("cmdk-cand-{idx}-{pid}")))
                .px(px(12.))
                .py(px(9.))
                .rounded(px(CONTROL_RADIUS))
                .flex()
                .items_center()
                .gap(px(11.))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, window, cx| {
                    if has_provides {
                        this.trigger_cmdk_inspect(u.clone(), Some(pid.clone()), window, cx);
                    } else {
                        this.submit_plain_from_cmdk(u.clone(), Some(pid.clone()), window, cx);
                    }
                }))
                .child(render_glyph(&pname))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(tr_format!(
                                    "由 {pname} 解析",
                                    "由 {pname} 解析",
                                    "Resolve with {pname}"
                                )),
                        )
                        .child(div().text_size(px(11.5)).text_color(theme::ink_3()).child(
                            if has_provides {
                                tr!(
                                    "预览容器或提取直链",
                                    "預覽容器或擷取直鏈",
                                    "Inspect container or extract file"
                                )
                            } else {
                                tr!(
                                    "网页流媒体与站点下载解析",
                                    "網頁串流媒體與站點下載解析",
                                    "Site download extractor"
                                )
                            },
                        )),
                )
                .child(widgets::kbd("↵"));
            let styled = if on {
                widgets::lit(row, Toward::Right, theme::accent())
            } else {
                row.border_1()
                    .border_color(gpui_kit::transparent_black())
                    .hover(|s| s.bg(theme::wash()))
            };
            rows.push(div().child(styled).into_any_element());
        }

        if allow_plain_download {
            let plain_idx = candidates.len();
            let on = plain_idx == clamped_focus;
            let u = url;
            let row =
                div()
                    .id("cmdk-cand-plain-url")
                    .px(px(12.))
                    .py(px(9.))
                    .rounded(px(CONTROL_RADIUS))
                    .flex()
                    .items_center()
                    .gap(px(11.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.submit_plain_from_cmdk(u.clone(), None, window, cx);
                    }))
                    .child(
                        div()
                            .w(px(22.))
                            .h(px(22.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(theme::outline())
                            .bg(theme::wash())
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(IconName::Download)
                                    .size(px(12.))
                                    .text_color(theme::ink_2()),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(tr!(
                                        "按普通链接下载",
                                        "按一般連結下載",
                                        "Download as plain URL"
                                    )),
                            )
                            .child(div().text_size(px(11.5)).text_color(theme::ink_3()).child(
                                tr!(
                                    "不经过插件，直接由下载引擎建立任务",
                                    "不經過外掛，直接由下載引擎建立任務",
                                    "Bypass plugins and create a direct download task"
                                ),
                            )),
                    )
                    .child(widgets::kbd("↵"));
            let styled = if on {
                widgets::lit(row, Toward::Right, theme::accent())
            } else {
                row.border_1()
                    .border_color(gpui_kit::transparent_black())
                    .hover(|s| s.bg(theme::wash()))
            };
            rows.push(div().child(styled).into_any_element());
        }

        let body = div()
            .p(px(12.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .children(rows)
            .overflow_y_scrollbar()
            .id("cmdk-ambiguous-scroll")
            .into_any_element();
        (Some(meta), body, None)
    }

    fn render_cmdk_legacy_or_plain(
        &mut self,
        url: String,
        plugin_id: Option<String>,
        cx: &mut Context<Self>,
    ) -> (Option<Div>, AnyElement, Option<Div>) {
        if let Some(CmdKVodState::Probing { .. }) = &self.cmdk_vod {
            let plain_url = url.clone();
            let plain_pid = plugin_id;
            let body = div()
                .p(px(20.))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::ink())
                                .child(tr!(
                                    "正在探测媒体画质与音轨字幕…",
                                    "正在探測媒體畫質與音軌字幕…",
                                    "Probing media quality, audio & subtitles…"
                                )),
                        )
                        .child(
                            widgets::mono(div())
                                .max_w(px(560.))
                                .truncate()
                                .text_size(px(11.5))
                                .text_color(theme::ink_3())
                                .child(url),
                        ),
                )
                .child(
                    Button::new(
                        "cmdk-vod-probing-direct",
                        tr!(
                            "直接转入下载舞台",
                            "直接轉入下載舞台",
                            "Send to download stage"
                        ),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.submit_plain_from_cmdk(
                            plain_url.clone(),
                            plain_pid.clone(),
                            window,
                            cx,
                        );
                    })),
                )
                .into_any_element();
            return (None, body, None);
        }

        if matches!(self.cmdk_vod, Some(CmdKVodState::Ready(_))) {
            return self.render_cmdk_vod_picker(url, plugin_id, cx);
        }

        let title = match &plugin_id {
            Some(pid) => {
                let pname = self.plugin_display_name(pid);
                tr_format!(
                    "由 {pname} 解析下载",
                    "由 {pname} 解析下載",
                    "Download via {pname}"
                )
            }
            None => tr!("按普通链接下载", "按一般連結下載", "Download as plain URL").to_owned(),
        };
        let u_click = url.clone();
        let pid_click = plugin_id;

        let row = widgets::lit(
            div()
                .id("cmdk-plain-submit-row")
                .p(px(12.))
                .rounded(px(CONTROL_RADIUS))
                .flex()
                .items_center()
                .gap(px(12.))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.submit_plain_from_cmdk(u_click.clone(), pid_click.clone(), window, cx);
                }))
                .child(
                    div()
                        .w(px(34.))
                        .h(px(34.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(theme::outline())
                        .bg(theme::wash())
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            Icon::new(IconName::Download)
                                .size(px(15.))
                                .text_color(theme::accent()),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(title),
                        )
                        .child(
                            widgets::mono(div())
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::ink_3())
                                .child(url),
                        ),
                )
                .child(widgets::kbd("↵")),
            Toward::Right,
            theme::accent(),
        );
        (None, div().p(px(14.)).child(row).into_any_element(), None)
    }

    /// 在 `⌘K` 浮层内挂载与主下载舞台完全同源的 `vod_picker` 统一视频选轨组件。
    fn render_cmdk_vod_picker(
        &mut self,
        raw_url: String,
        plugin_id: Option<String>,
        cx: &mut Context<Self>,
    ) -> (Option<Div>, AnyElement, Option<Div>) {
        let (
            meta,
            spec,
            clip_enabled,
            has_clip_text,
            clip_validation,
            start_input,
            end_input,
            name_input,
            custom_name,
            initial_stem,
            raw_suffix,
            folder,
            folder_source,
            output_result,
            free_space,
            user_expanded,
            picker_ready,
            submitting,
        ) = {
            let settings = self.tasks.read(cx).settings().clone();
            let Some(CmdKVodState::Ready(picker)) = &self.cmdk_vod else {
                return (None, div().into_any_element(), None);
            };
            let meta = crate::vod_picker::VodMediaMeta::from_offer(
                &picker.preview.offer,
                &picker.preview.title,
                &picker.preview.url,
                picker.preview.thumbnail.as_deref(),
                picker.preview.uploader.as_deref(),
            );
            let spec = crate::vod_picker::build_standalone_vod_spec(
                &picker.preview.offer,
                &picker.picks,
                Some(&settings),
            );
            let clip_validation = picker.picks.clip_validation(&picker.preview.offer);
            let has_clip_text = !picker.picks.clip_start_text.trim().is_empty()
                || !picker.picks.clip_end_text.trim().is_empty();
            (
                meta,
                spec,
                picker.picks.clip_enabled,
                has_clip_text,
                clip_validation,
                picker.clip_start_input.clone(),
                picker.clip_end_input.clone(),
                picker.name_input.clone(),
                picker.custom_name.clone(),
                picker.initial_stem.clone(),
                picker.suffix.clone(),
                picker.picks.folder.clone(),
                picker.picks.folder_source,
                picker.output_result.clone(),
                picker.free_space.clone(),
                picker.user_expanded,
                picker.ready(),
                picker.submitting,
            )
        };

        let decoded_thumb = meta
            .thumbnail_url
            .as_deref()
            .and_then(|u| self.images.get_or_queue(u));
        let on_duplicate = self.tasks.read(cx).settings().on_duplicate;
        let recent_folder = self
            .cmdk_recent_folders
            .iter()
            .find(|p| **p != folder)
            .cloned();

        let crate::vod_picker::StandaloneVodSpec {
            choosing:
                crate::stage::Choosing {
                    options,
                    groups,
                    can_clip,
                    missing_required,
                },
            notes,
            primary_label,
            primary_detail,
            ready: spec_ready,
            total_duration,
        } = spec;

        let entity = cx.entity();
        let mut sections: Vec<AnyElement> = Vec::new();
        sections.push(
            crate::vod_picker::render_media_header(&meta, decoded_thumb, true).into_any_element(),
        );
        if let Some(ref missing) = missing_required {
            sections.push(
                crate::vod_picker::render_missing_required_banner(missing).into_any_element(),
            );
        }
        if let crate::stage::Options::Tiers { items, .. } = options
            && !items.is_empty()
        {
            let ent = entity.clone();
            sections.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(widgets::caption(tr!(
                        "清晰度与画质",
                        "清晰度與畫質",
                        "Quality"
                    )))
                    .child(crate::vod_picker::render_options_list(
                        "cmdk-vod",
                        items,
                        Toward::Left,
                        move |at, window, cx| {
                            ent.update(cx, |this, cx| {
                                this.apply_cmdk_vod_pick(crate::stage::Pick::Tier(at), window, cx);
                            });
                        },
                    ))
                    .into_any_element(),
            );
        }
        if !groups.is_empty() {
            let ent_pick = entity.clone();
            let ent_folder = entity.clone();
            sections.push(
                crate::vod_picker::render_groups_row(
                    "cmdk-vod",
                    groups,
                    Toward::Left,
                    move |pick, window, cx| {
                        ent_pick.update(cx, |this, cx| {
                            this.apply_cmdk_vod_pick(pick, window, cx);
                        });
                    },
                    move |window, cx| {
                        ent_folder.update(cx, |this, cx| {
                            this.pick_cmdk_vod_folder(window, cx);
                        });
                    },
                )
                .into_any_element(),
            );
        }
        if can_clip {
            let ent_toggle = entity.clone();
            let ent_clear = entity.clone();
            let s_clear = start_input.clone();
            let e_clear = end_input.clone();
            sections.push(
                crate::vod_picker::render_clip_section(
                    crate::vod_picker::ClipSectionSpec {
                        id_prefix: "cmdk-vod",
                        clip_enabled,
                        has_input_text: has_clip_text,
                        start_input: &start_input,
                        end_input: &end_input,
                        validation: clip_validation,
                        total_duration,
                        toward: Toward::Left,
                    },
                    move |window, cx| {
                        ent_toggle.update(cx, |this, cx| {
                            this.apply_cmdk_vod_pick(crate::stage::Pick::ToggleClip, window, cx);
                        });
                    },
                    move |window, cx| {
                        ent_clear.update(cx, |this, cx| {
                            s_clear.update(cx, |s, cx| s.set_value(String::new(), window, cx));
                            e_clear.update(cx, |e, cx| e.set_value(String::new(), window, cx));
                            this.apply_cmdk_vod_pick(
                                crate::stage::Pick::ClipTimes {
                                    start: String::new(),
                                    end: String::new(),
                                },
                                window,
                                cx,
                            );
                        });
                    },
                )
                .into_any_element(),
            );
        }
        if !notes.is_empty() {
            sections.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .children(notes.into_iter().map(|n| widgets::note(n.text, n.warn)))
                    .into_any_element(),
            );
        }
        let name_input_for_expand = name_input.clone();
        sections.push(
            crate::vod_picker::render_destination_bar(
                crate::vod_picker::DestinationBarSpec {
                    id_prefix: "cmdk-vod",
                    input: &name_input,
                    custom_name: custom_name.as_deref(),
                    initial_stem: initial_stem.as_deref(),
                    raw_suffix: &raw_suffix,
                    folder: &folder,
                    folder_source,
                    recent_folder,
                    home: self.home.as_deref(),
                    on_duplicate,
                    over_limit: None,
                    result: output_result.as_ref(),
                    free: free_space.as_ref(),
                    user_expanded,
                },
                crate::vod_picker::DestinationBarCallbacks {
                    on_set_expanded: {
                        let ent = entity.clone();
                        Box::new(move |expanded, window, cx| {
                            ent.update(cx, |this, cx| {
                                if let Some(CmdKVodState::Ready(picker)) = &mut this.cmdk_vod {
                                    picker.user_expanded = expanded;
                                    if expanded {
                                        name_input_for_expand.update(cx, |st, cx| {
                                            st.focus(window, cx);
                                            st.select_all(window, cx);
                                        });
                                    } else {
                                        this.cmdk.input.update(cx, |st, cx| st.focus(window, cx));
                                    }
                                    cx.notify();
                                }
                            });
                        })
                    },
                    on_pick_folder: {
                        let ent = entity.clone();
                        Box::new(move |window, cx| {
                            ent.update(cx, |this, cx| this.pick_cmdk_vod_folder(window, cx));
                        })
                    },
                    on_reset_folder: {
                        let ent = entity.clone();
                        Box::new(move |window, cx| {
                            ent.update(cx, |this, cx| {
                                this.apply_cmdk_vod_pick(
                                    crate::stage::Pick::DefaultFolder,
                                    window,
                                    cx,
                                );
                            });
                        })
                    },
                    on_use_recent_folder: {
                        let ent = entity.clone();
                        Box::new(move |path, window, cx| {
                            ent.update(cx, |this, cx| {
                                this.apply_cmdk_vod_pick(
                                    crate::stage::Pick::Folder(path),
                                    window,
                                    cx,
                                );
                            });
                        })
                    },
                    on_use_suggested_stem: {
                        let ent = entity.clone();
                        Box::new(move |stem, window, cx| {
                            ent.update(cx, |this, cx| {
                                if let Some(CmdKVodState::Ready(picker)) = &mut this.cmdk_vod {
                                    picker.custom_name = Some(stem.clone());
                                    picker.name_input.update(cx, |st, cx| {
                                        st.set_value(stem, window, cx);
                                    });
                                    this.check_cmdk_vod_output(false, window, cx);
                                }
                            });
                        })
                    },
                    on_recheck: {
                        let ent = entity.clone();
                        Box::new(move |window, cx| {
                            ent.update(cx, |this, cx| {
                                this.check_cmdk_vod_output(false, window, cx);
                            });
                        })
                    },
                },
            )
            .into_any_element(),
        );

        let body = div()
            .id("cmdk-vod-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .p(px(18.))
            .flex()
            .flex_col()
            .gap(px(14.))
            .children(sections)
            .into_any_element();

        let mod_hint = if cfg!(target_os = "macos") {
            "⌘↵"
        } else {
            "Ctrl+↵"
        };
        let btn_text = match &primary_detail {
            Some(det) if !det.is_empty() => format!("{primary_label} · {det}  {mod_hint}"),
            _ => format!("{primary_label}  {mod_hint}"),
        };
        let can_submit = spec_ready && picker_ready && !submitting;

        let footer = div()
            .px(px(18.))
            .py(px(11.))
            .border_t_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                Button::new(
                    "cmdk-vod-open-stage",
                    tr!("在下载舞台打开", "在下載舞台開啟", "Open in download stage"),
                    Kind::Text,
                )
                .size(Size::Small)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.submit_plain_from_cmdk(raw_url.clone(), plugin_id.clone(), window, cx);
                })),
            )
            .child(
                Button::new("cmdk-vod-confirm", btn_text, Kind::Primary)
                    .size(Size::Small)
                    .disabled(!can_submit)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.submit_cmdk_vod_picker(window, cx);
                    })),
            );

        (None, body, Some(footer))
    }

    /// 渲染统一搜索与空查询速跳视图（范围页签 + 计数 + 来源状态 + 结果列表）。
    fn render_cmdk_search_content(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (Option<Div>, AnyElement, Option<Div>) {
        let scopes = self.available_cmdk_scopes();
        let active_scope = if scopes.contains(&self.cmdk.scope) {
            self.cmdk.scope
        } else {
            scopes.first().copied().unwrap_or(CmdKScope::All)
        };

        let all_hits = self.collect_cmdk_hits(CmdKScope::All);
        let video_count = all_hits.iter().filter(|h| h.is_video_hit()).count();
        let torrent_count = all_hits.iter().filter(|h| h.is_torrent_hit()).count();
        let places_count = all_hits.iter().filter(|h| h.is_places_hit()).count();
        let other_count = all_hits
            .iter()
            .filter(|h| matches!(h, CmdKSearchHit::RemoteGeneric { .. }))
            .count();
        let visible_hits: Vec<CmdKSearchHit> = all_hits
            .into_iter()
            .filter(|h| match active_scope {
                CmdKScope::All => true,
                CmdKScope::Video => h.is_video_hit(),
                CmdKScope::Torrent => h.is_torrent_hit(),
                CmdKScope::Places => h.is_places_hit(),
                CmdKScope::Other => matches!(h, CmdKSearchHit::RemoteGeneric { .. }),
            })
            .collect();

        let has_query = !self.cmdk.query.trim().is_empty();
        let total_src = self.cmdk.search_total_sources + self.cmdk.stream_statuses.len();
        let done_src = self.cmdk.search_done_sources + self.cmdk.stream_statuses.len();
        let failed_src = self.cmdk.failed_sources.len();

        let status_text = if has_query && (total_src > 0 || self.cmdk.stream_running) {
            let mut ok_latencies: Vec<u64> = Vec::new();
            let mut circuit_names: Vec<String> = Vec::new();
            let mut ok_stream_cnt = 0usize;
            for st in &self.cmdk.stream_statuses {
                match &st.state {
                    SourceQueryState::Ok { latency_ms, .. } => {
                        ok_stream_cnt += 1;
                        ok_latencies.push(*latency_ms);
                    }
                    SourceQueryState::CircuitOpen { .. } | SourceQueryState::TimedOut { .. } => {
                        circuit_names.push(st.source_name.clone());
                    }
                    SourceQueryState::Failed { .. } | SourceQueryState::Pending => {}
                }
            }
            let total_ok = ok_stream_cnt + self.cmdk.search_done_sources.saturating_sub(failed_src);
            if self.cmdk.stream_running
                || self.cmdk.search_done_sources < self.cmdk.search_total_sources
            {
                Some(tr_format!(
                    "流式并发聚合中 · {total_ok} 源已返回…",
                    "串流並行聚合中 · {total_ok} 源已回傳…",
                    "Streaming search · {total_ok} responded…"
                ))
            } else if !circuit_names.is_empty() {
                let first_c = &circuit_names[0];
                Some(tr_format!(
                    "{total_ok}/{total_src} 源已返回 · {first_c} 超时已熔断",
                    "{total_ok}/{total_src} 源已回傳 · {first_c} 逾時已熔斷",
                    "{total_ok}/{total_src} responded · {first_c} circuit open"
                ))
            } else if !ok_latencies.is_empty() {
                let min_ms = ok_latencies.iter().copied().min().unwrap_or(0);
                let max_ms = ok_latencies.iter().copied().max().unwrap_or(0);
                Some(tr_format!(
                    "{total_ok}/{total_src} 源已返回 ({min_ms}–{max_ms} ms)",
                    "{total_ok}/{total_src} 源已回傳 ({min_ms}–{max_ms} ms)",
                    "{total_ok}/{total_src} responded ({min_ms}–{max_ms} ms)"
                ))
            } else if failed_src > 0 {
                Some(tr_format!(
                    "{total_ok} 个来源已返回 · {failed_src} 个返回错误",
                    "{total_ok} 個來源已回傳 · {failed_src} 個回傳錯誤",
                    "{total_ok} responded · {failed_src} errors"
                ))
            } else {
                Some(tr_format!(
                    "{done_src} 个来源已返回",
                    "{done_src} 個來源已回傳",
                    "{done_src} sources responded"
                ))
            }
        } else {
            None
        };

        // 范围页签条（.kmeta）
        let meta_bar = (scopes.len() > 1 || status_text.is_some()).then(|| {
            div()
                .px(px(16.))
                .py(px(8.))
                .border_b_1()
                .border_color(theme::rule())
                .flex_none()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .children(scopes.iter().copied().map(|sc| {
                            let on = sc == active_scope;
                            let count = match sc {
                                CmdKScope::All => {
                                    video_count + torrent_count + places_count + other_count
                                }
                                CmdKScope::Video => video_count,
                                CmdKScope::Torrent => torrent_count,
                                CmdKScope::Places => places_count,
                                CmdKScope::Other => other_count,
                            };
                            div()
                                .id(SharedString::from(format!("cmdk-scope-{sc:?}")))
                                .h(px(26.))
                                .px(px(10.))
                                .rounded(px(7.))
                                .border_1()
                                .border_color(if on {
                                    theme::alpha(theme::accent(), 0.48)
                                } else {
                                    gpui_kit::transparent_black()
                                })
                                .bg(if on {
                                    theme::alpha(theme::accent(), 0.14)
                                } else {
                                    gpui_kit::transparent_black()
                                })
                                .hover(|s| s.bg(theme::wash()))
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .text_size(px(12.))
                                .text_color(if on { theme::ink() } else { theme::ink_3() })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.cmdk.scope = sc;
                                    this.cmdk.focused_hit = 0;
                                    cx.notify();
                                }))
                                .child(sc.label())
                                .when(has_query || count > 0, |tab| {
                                    tab.child(
                                        widgets::mono(div())
                                            .text_size(px(11.))
                                            .text_color(if on {
                                                theme::accent()
                                            } else {
                                                theme::ink_3()
                                            })
                                            .child(count.to_string()),
                                    )
                                })
                        }))
                        .when(scopes.len() > 1, |row| {
                            row.child(
                                div()
                                    .ml(px(6.))
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .text_size(px(11.5))
                                    .text_color(theme::ink_3())
                                    .child(widgets::kbd("Tab"))
                                    .child(tr!("切换范围", "切換範圍", "Switch scope")),
                            )
                        }),
                )
                .when_some(status_text, |bar, st| {
                    bar.child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme::ink_3())
                            .child(st),
                    )
                })
        });

        let failure_banners =
            self.render_failed_search_banners(&self.cmdk.failed_sources, true, cx);

        let history_and_favs = (!has_query)
            .then(|| self.render_cmdk_history_and_favorites(cx))
            .flatten();

        if visible_hits.is_empty() {
            let empty_msg = if has_query
                && (self.cmdk.stream_running || (total_src > 0 && done_src < total_src))
            {
                tr!(
                    "正在并发检索跨源匹配条目…",
                    "正在並行檢索跨源相符項目…",
                    "Searching across sources…"
                )
            } else if has_query {
                tr!(
                    "未找到匹配的条目",
                    "找不到相符的項目",
                    "No matching items found"
                )
            } else {
                tr!(
                    "粘贴链接直接解析，或输入关键词跨源搜索影视、磁力种子与位置仓库",
                    "貼上連結直接解析，或輸入關鍵字跨源搜尋影視、磁力種子與位置儲存庫",
                    "Paste a URL to inspect, or search video, magnets, and places"
                )
            };
            let body = div()
                .min_h(px(150.))
                .p(px(16.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .children(history_and_favs)
                .children(failure_banners)
                .child(
                    div()
                        .flex_1()
                        .py(px(16.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(13.))
                        .text_color(theme::ink_3())
                        .child(empty_msg),
                )
                .into_any_element();
            return (meta_bar, body, None);
        }

        let clamped_focus = self
            .cmdk
            .focused_hit
            .min(visible_hits.len().saturating_sub(1));
        let mut rows: Vec<AnyElement> = Vec::with_capacity(visible_hits.len() + 6);
        if let Some(hf) = history_and_favs {
            rows.push(hf.mb(px(8.)).into_any_element());
        }
        if let Some(banners) = failure_banners {
            rows.push(banners.mb(px(6.)).into_any_element());
        }

        // 按语义分区（影视作品双列海报卡 / 磁力资源 / 位置与仓库）清晰呈现，彻底消除混排大杂烩
        let video_hits: Vec<(usize, &CmdKSearchHit)> = visible_hits
            .iter()
            .enumerate()
            .filter(|(_, h)| h.is_video_hit())
            .collect();
        let torrent_hits: Vec<(usize, &CmdKSearchHit)> = visible_hits
            .iter()
            .enumerate()
            .filter(|(_, h)| h.is_torrent_hit())
            .collect();
        let place_hits: Vec<(usize, &CmdKSearchHit)> = visible_hits
            .iter()
            .enumerate()
            .filter(|(_, h)| !h.is_video_hit() && !h.is_torrent_hit())
            .collect();

        let render_section_heading = |title: &'static str, count: usize| -> AnyElement {
            div()
                .px(px(6.))
                .pt(px(8.))
                .pb(px(4.))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::ink_3())
                        .child(title),
                )
                .child(
                    widgets::mono(div())
                        .text_size(px(11.))
                        .text_color(theme::ink_3())
                        .child(count.to_string()),
                )
                .into_any_element()
        };

        if !video_hits.is_empty() {
            rows.push(render_section_heading(
                tr!("影视作品", "影視作品", "Video Works"),
                video_hits.len(),
            ));
            for chunk in video_hits.chunks(2) {
                let mut pair: Vec<AnyElement> = Vec::with_capacity(2);
                for &(idx, hit) in chunk {
                    pair.push(self.render_cmdk_video_card(idx, hit, idx == clamped_focus, cx));
                }
                if pair.len() == 1 {
                    pair.push(div().flex_1().min_w_0().into_any_element());
                }
                rows.push(
                    div()
                        .w_full()
                        .flex()
                        .items_stretch()
                        .gap(px(8.))
                        .mb(px(6.))
                        .children(pair)
                        .into_any_element(),
                );
            }
        }

        if !torrent_hits.is_empty() {
            rows.push(render_section_heading(
                tr!("磁力资源", "磁力資源", "Magnet Releases"),
                torrent_hits.len(),
            ));
            for &(idx, hit) in &torrent_hits {
                rows.push(self.render_cmdk_hit_row(idx, hit, idx == clamped_focus, cx));
            }
        }

        if !place_hits.is_empty() {
            rows.push(render_section_heading(
                tr!("位置与仓库", "位置與倉庫", "Places & Repositories"),
                place_hits.len(),
            ));
            for &(idx, hit) in &place_hits {
                rows.push(self.render_cmdk_hit_row(idx, hit, idx == clamped_focus, cx));
            }
        }

        let body = div()
            .flex_1()
            .min_h_0()
            .p(px(12.))
            .flex()
            .flex_col()
            .gap(px(3.))
            .children(rows)
            .overflow_y_scrollbar()
            .id("cmdk-hits-scroll")
            .into_any_element();

        let footer = div()
            .px(px(16.))
            .py(px(8.))
            .border_t_1()
            .border_color(theme::rule())
            .bg(theme::sunken())
            .flex_none()
            .flex()
            .items_center()
            .gap(px(14.))
            .text_size(px(11.5))
            .text_color(theme::ink_3())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .child(widgets::kbd("↑↓"))
                    .child(tr!("选择", "選擇", "Select")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .child(widgets::kbd("↵"))
                    .child(tr!("打开或下载", "開啟或下載", "Open or download")),
            );

        (meta_bar, body, Some(footer))
    }

    /// `⌘K` 影视作品双列横向海报卡片（`2:3` 缩略海报或艺术占位，彻底消灭截断的 `VO` 方块与英文枚举裸奔）。
    fn render_cmdk_video_card(
        &mut self,
        idx: usize,
        hit: &CmdKSearchHit,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let CmdKSearchHit::RemoteVideo(work) = hit else {
            return self.render_cmdk_hit_row(idx, hit, focused, cx);
        };
        let poster_vis: AnyElement = if let Some(url) = work.poster.as_deref() {
            let decoded = self.images.get_or_queue(url);
            render_artwork(
                decoded,
                &work.merge_key,
                &work.title,
                ImageAspect::Poster,
                44.,
                66.,
                7.,
            )
            .into_any_element()
        } else {
            let ch = work
                .title
                .trim()
                .chars()
                .find(|c| !c.is_whitespace() && !c.is_ascii_punctuation())
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_else(|| "影".to_owned());
            div()
                .w(px(44.))
                .h(px(66.))
                .rounded(px(7.))
                .border_1()
                .border_color(theme::alpha(theme::accent(), 0.28))
                .bg(theme::sunken())
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(16.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::accent())
                .child(ch)
                .into_any_element()
        };

        let kind_label = crate::video::localize_kind_code(&work.kind);
        let src_n = work.sources.len().max(1);
        let mut meta_parts = Vec::new();
        if let Some(y) = work.year {
            meta_parts.push(y.to_string());
        }
        meta_parts.push(kind_label);
        meta_parts.push(tr_format!(
            "{src_n} 个片源",
            "{src_n} 個片源",
            "{src_n} src"
        ));

        let hit_clone = hit.clone();
        div()
            .id(SharedString::from(format!("cmdk-vid-card-{idx}")))
            .flex_1()
            .min_w_0()
            .p(px(9.))
            .rounded(px(CONTROL_RADIUS + 2.))
            .border_1()
            .border_color(if focused {
                theme::alpha(theme::accent(), 0.6)
            } else {
                theme::rule()
            })
            .bg(if focused {
                theme::alpha(theme::accent(), 0.12)
            } else {
                theme::wash()
            })
            .hover(|s| {
                s.bg(theme::hover())
                    .border_color(theme::alpha(theme::accent(), 0.45))
            })
            .flex()
            .items_center()
            .gap(px(11.))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.cmdk.focused_hit = idx;
                this.activate_cmdk_hit(hit_clone.clone(), window, cx);
            }))
            .child(poster_vis)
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
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(13.2))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink())
                                    .child(work.title.clone()),
                            )
                            .when_some(work.rating.clone(), |row, r| {
                                row.child(
                                    widgets::mono(div())
                                        .flex_none()
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(theme::alpha(theme::accent(), 0.14))
                                        .text_size(px(10.8))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme::accent())
                                        .child(r),
                                )
                            }),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.6))
                            .text_color(theme::ink_3())
                            .child(meta_parts.join(" · ")),
                    )
                    .when_some(work.update_badge.clone(), |col, badge| {
                        col.child(
                            div()
                                .truncate()
                                .text_size(px(11.))
                                .text_color(theme::ink_2())
                                .child(badge),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_cmdk_hit_row(
        &mut self,
        idx: usize,
        hit: &CmdKSearchHit,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (visual, title, badges, subtitle, action_hint): (
            AnyElement,
            String,
            Vec<String>,
            String,
            &'static str,
        ) = match hit {
            CmdKSearchHit::Pinned(pin) => {
                let sub_base = pin
                    .subtitle
                    .clone()
                    .unwrap_or_else(|| self.plugin_display_name(&pin.plugin_id));
                let sub = tr_format!(
                    "收藏 · {sub_base}",
                    "常用 · {sub_base}",
                    "Pinned · {sub_base}"
                );
                (
                    render_glyph(&sub_base).into_any_element(),
                    pin.title.clone(),
                    Vec::new(),
                    sub,
                    tr!("打开", "開啟", "Open"),
                )
            }
            CmdKSearchHit::Account(acc) => {
                let ptitle =
                    crate::i18n::plugin(&acc.plugin_name, &acc.plugin_name_i18n).to_owned();
                let title = acc
                    .account_name
                    .clone()
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| ptitle.clone());
                let handle = acc.account_handle.as_deref().unwrap_or("");
                let sub = if handle.is_empty() {
                    tr_format!("账号 · {ptitle}", "帳號 · {ptitle}", "Account · {ptitle}")
                } else {
                    tr_format!(
                        "账号 · {ptitle} · {handle}",
                        "帳號 · {ptitle} · {handle}",
                        "Account · {ptitle} · {handle}"
                    )
                };
                (
                    render_glyph(&ptitle).into_any_element(),
                    title,
                    Vec::new(),
                    sub,
                    tr!("打开", "開啟", "Open"),
                )
            }
            CmdKSearchHit::Recent(rec) => {
                let pname = self.plugin_display_name(&rec.plugin_id);
                let sub = tr_format!(
                    "最近打开 · {pname}",
                    "最近開啟 · {pname}",
                    "Recent · {pname}"
                );
                (
                    render_glyph(&pname).into_any_element(),
                    rec.title.clone(),
                    Vec::new(),
                    sub,
                    tr!("打开", "開啟", "Open"),
                )
            }
            CmdKSearchHit::StageStorageDir {
                plugin_name,
                root_name,
                name,
                ..
            } => (
                div()
                    .w(px(34.))
                    .h(px(34.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme::alpha(theme::accent(), 0.28))
                    .bg(theme::alpha(theme::accent(), 0.11))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(IconName::Folder)
                            .size(px(15.))
                            .text_color(theme::accent()),
                    )
                    .into_any_element(),
                name.clone(),
                Vec::new(),
                format!("{plugin_name} · {root_name}"),
                tr!("进入", "進入", "Open"),
            ),
            CmdKSearchHit::StageStorageFile {
                plugin_name,
                name,
                size,
                ..
            } => {
                let sub = match size {
                    Some(sz) => format!("{plugin_name} · {}", format::bytes(*sz)),
                    None => plugin_name.clone(),
                };
                (
                    widgets::mono(div())
                        .w(px(34.))
                        .h(px(34.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(theme::rule())
                        .bg(theme::wash())
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(9.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::ink_2())
                        .child(file_ext_badge(name))
                        .into_any_element(),
                    name.clone(),
                    Vec::new(),
                    sub,
                    tr!("下载", "下載", "Download"),
                )
            }
            CmdKSearchHit::RemoteGeneric {
                plugin_name, item, ..
            } => {
                let vis = if let Some(img_spec) = &item.image {
                    let decoded = self.images.get_or_queue(&img_spec.url);
                    let (w, h) = match img_spec.aspect {
                        ImageAspect::Wide => (52., 32.),
                        ImageAspect::Poster => (30., 42.),
                        ImageAspect::Square | ImageAspect::Icon => (36., 36.),
                    };
                    render_artwork(decoded, &item.id, &item.title, img_spec.aspect, w, h, 7.)
                        .into_any_element()
                } else {
                    render_glyph(plugin_name).into_any_element()
                };
                let attr_parts = summarize_header_attrs(&item.attrs);
                let mut sub_parts = vec![plugin_name.clone()];
                if let Some(s) = &item.subtitle
                    && !s.trim().is_empty()
                {
                    sub_parts.push(s.clone());
                }
                sub_parts.extend(attr_parts.into_iter().take(3));
                let is_dl = generic_item_to_download(item).is_some();
                (
                    vis,
                    item.title.clone(),
                    item.badges.clone(),
                    sub_parts.join(" · "),
                    if is_dl {
                        tr!("下载", "下載", "Download")
                    } else {
                        tr!("打开", "開啟", "Open")
                    },
                )
            }
            CmdKSearchHit::RemoteVideo(work) => {
                let vis = if let Some(url) = work.poster.as_deref() {
                    let decoded = self.images.get_or_queue(url);
                    render_artwork(
                        decoded,
                        &work.merge_key,
                        &work.title,
                        ImageAspect::Poster,
                        30.,
                        42.,
                        6.,
                    )
                    .into_any_element()
                } else {
                    render_glyph(tr!("影视", "影視", "Film")).into_any_element()
                };
                let src_n = work.sources.len().max(1);
                let mut badges = vec![tr_format!(
                    "{src_n} 源可用",
                    "{src_n} 源可用",
                    "{src_n} source(s)"
                )];
                if work.is_fuzzy_match {
                    badges.push(tr!("可能是同一部", "可能是同一部", "Possible match").to_owned());
                }
                let mut parts = Vec::new();
                if let Some(y) = work.year {
                    parts.push(y.to_string());
                }
                parts.push(crate::video::localize_kind_code(&work.kind));
                if let Some(r) = &work.region {
                    parts.push(r.clone());
                }
                let src_names: String = work
                    .sources
                    .iter()
                    .take(2)
                    .map(|s| s.instance_name.as_str())
                    .collect::<Vec<_>>()
                    .join(" · ");
                if !src_names.is_empty() {
                    parts.push(src_names);
                }
                (
                    vis,
                    work.title.clone(),
                    badges,
                    parts.join(" · "),
                    tr!("在影视中打开", "在影視中開啟", "Open in Video"),
                )
            }
            CmdKSearchHit::RemoteTorrent(item) => {
                let badges = vec![tr_format!(
                    "{} 个磁力源",
                    "{} 個磁力源",
                    "{} source(s)",
                    item.hit_sources.len()
                )];
                let src_names: String = item
                    .hit_sources
                    .iter()
                    .take(2)
                    .map(|s| s.instance_name.as_str())
                    .collect::<Vec<_>>()
                    .join(" · ");
                let seeds_label = tr_format!("{} 做种", "{} 做種", "{} seeds", item.seeders);
                let sub = format!(
                    "{} · {} · {}",
                    format::bytes(item.size),
                    seeds_label,
                    src_names
                );
                (
                    widgets::mono(div())
                        .w(px(34.))
                        .h(px(34.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(theme::alpha(theme::accent(), 0.36))
                        .bg(theme::alpha(theme::accent(), 0.10))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::accent())
                        .child(tr!("磁力", "磁力", "Magnet"))
                        .into_any_element(),
                    item.name.clone(),
                    badges,
                    sub,
                    tr!("↓ 下载", "↓ 下載", "↓ Download"),
                )
            }
        };

        let torrent_quick_actions: Option<AnyElement> = match hit {
            CmdKSearchHit::RemoteTorrent(item) => {
                let item_stream = (**item).clone();
                let item_dl = (**item).clone();
                Some(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            div()
                                .id(SharedString::from(format!("cmdk-bt-dl-{idx}")))
                                .h(px(24.))
                                .px(px(8.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(theme::alpha(theme::accent(), 0.45))
                                .bg(theme::alpha(theme::accent(), 0.14))
                                .hover(|s| s.bg(theme::alpha(theme::accent(), 0.24)))
                                .flex()
                                .items_center()
                                .text_size(px(11.2))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::accent())
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.record_current_cmdk_history(cx);
                                    this.enqueue_cmdk_torrent(item_dl.clone(), false, window, cx);
                                }))
                                .child(tr!("↓ 下载", "↓ 下載", "↓ Download")),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("cmdk-bt-stream-{idx}")))
                                .h(px(24.))
                                .px(px(8.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(theme::rule())
                                .bg(theme::wash())
                                .hover(|s| {
                                    s.border_color(theme::alpha(theme::accent(), 0.45))
                                        .text_color(theme::ink())
                                })
                                .flex()
                                .items_center()
                                .text_size(px(11.2))
                                .text_color(theme::ink_2())
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.record_current_cmdk_history(cx);
                                    this.enqueue_cmdk_torrent(
                                        item_stream.clone(),
                                        true,
                                        window,
                                        cx,
                                    );
                                }))
                                .child(tr!("▶ 边下边播", "▶ 邊下邊播", "▶ Stream")),
                        )
                        .into_any_element(),
                )
            }
            _ => None,
        };

        let hit_clone = hit.clone();
        let row = div()
            .id(SharedString::from(format!("cmdk-hit-row-{idx}")))
            .px(px(11.))
            .py(px(8.))
            .rounded(px(CONTROL_RADIUS))
            .flex()
            .items_center()
            .gap(px(11.))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.cmdk.focused_hit = idx;
                this.activate_cmdk_hit(hit_clone.clone(), window, cx);
            }))
            .child(visual)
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
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(title),
                            )
                            .children(badges.into_iter().take(2).map(|b| render_badge(b, false))),
                    )
                    .child(match hit {
                        CmdKSearchHit::RemoteTorrent(item) => {
                            let src_names: String = item
                                .hit_sources
                                .iter()
                                .take(2)
                                .map(|s| s.instance_name.as_str())
                                .collect::<Vec<_>>()
                                .join(" · ");
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .min_w_0()
                                .text_size(px(11.8))
                                .text_color(theme::ink_3())
                                .child(
                                    widgets::mono(div())
                                        .flex_none()
                                        .text_color(theme::ink_2())
                                        .child(format::bytes(item.size)),
                                )
                                .child("·")
                                .child(
                                    widgets::mono(div())
                                        .flex_none()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(gpui_kit::rgb(0x4AE3A7))
                                        .child(format!("S: {}", item.seeders)),
                                )
                                .when(!src_names.is_empty(), |r| {
                                    r.child("·")
                                        .child(div().min_w_0().truncate().child(src_names))
                                })
                                .into_any_element()
                        }
                        _ => div()
                            .truncate()
                            .text_size(px(11.8))
                            .text_color(theme::ink_3())
                            .child(subtitle)
                            .into_any_element(),
                    }),
            )
            .child(if let Some(actions) = torrent_quick_actions {
                actions
            } else {
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(11.5))
                    .text_color(if focused {
                        theme::accent()
                    } else {
                        theme::ink_3()
                    })
                    .child(action_hint)
                    .when(focused, |r| r.child(widgets::kbd("↵")))
                    .into_any_element()
            });

        let styled = if focused {
            widgets::lit(row, Toward::Right, theme::accent())
        } else {
            row.border_1()
                .border_color(gpui_kit::transparent_black())
                .hover(|s| s.bg(theme::wash()))
        };
        div().child(styled).into_any_element()
    }

    pub(super) fn render_failed_search_banners(
        &self,
        failures: &[FailedSearchSource],
        from_cmdk: bool,
        cx: &Context<Self>,
    ) -> Option<Div> {
        if failures.is_empty() {
            return None;
        }
        let items: Vec<AnyElement> = failures
            .iter()
            .enumerate()
            .map(|(i, fail)| {
                let pid = fail.plugin_id.clone();
                let can_login = fail.can_login;
                div()
                    .px(px(12.))
                    .py(px(9.))
                    .rounded(px(CONTROL_RADIUS))
                    .border_1()
                    .border_color(theme::alpha(theme::warn(), 0.38))
                    .bg(theme::alpha(theme::warn(), 0.08))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::warn())
                                    .child(fail.plugin_name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .line_height(px(17.))
                                    .text_color(theme::ink_2())
                                    .child(fail.message.clone()),
                            ),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!(
                                "search-fail-act-{}-{i}",
                                if from_cmdk { "cmdk" } else { "ov" }
                            )),
                            if can_login {
                                tr!("登录 / 配置 →", "登入 / 設定 →", "Sign in / Configure →")
                            } else {
                                tr!("打开插件页 →", "開啟外掛頁 →", "Open plugin →")
                            },
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if can_login {
                                    this.open_plugin_and_start_login(pid.clone(), window, cx);
                                } else {
                                    this.close_cmdk(window, cx);
                                    this.enter_plugin_page(pid.clone(), None, false, window, cx);
                                    cx.emit(PlacesEvent::SwitchSection(
                                        super::WorkspaceSection::Places,
                                    ));
                                }
                            },
                        )),
                    )
                    .into_any_element()
            })
            .collect();
        Some(div().flex().flex_col().gap(px(6.)).children(items))
    }

    pub(super) fn activate_cmdk_hit(
        &mut self,
        hit: CmdKSearchHit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match hit {
            CmdKSearchHit::Pinned(pin) => {
                self.close_cmdk(window, cx);
                self.single_viewing_stage = true;
                self.open_pinned_place(&pin, window, cx);
                cx.emit(PlacesEvent::SwitchSection(super::WorkspaceSection::Places));
            }
            CmdKSearchHit::Account(acc) => {
                self.close_cmdk(window, cx);
                self.single_viewing_stage = true;
                self.open_account_row(&acc, window, cx);
                cx.emit(PlacesEvent::SwitchSection(super::WorkspaceSection::Places));
            }
            CmdKSearchHit::Recent(rec) => {
                self.close_cmdk(window, cx);
                self.single_viewing_stage = true;
                self.open_recent_place(&rec, window, cx);
                cx.emit(PlacesEvent::SwitchSection(super::WorkspaceSection::Places));
            }
            CmdKSearchHit::StageStorageDir {
                root,
                root_name,
                root_kind,
                path,
                ..
            } => {
                self.close_cmdk(window, cx);
                self.single_viewing_stage = true;
                self.navigate_storage_dir(
                    DatasetHost::PlacesStage,
                    StorageDirNav {
                        root,
                        root_name,
                        root_kind,
                        path,
                    },
                    window,
                    cx,
                );
                cx.emit(PlacesEvent::SwitchSection(super::WorkspaceSection::Places));
            }
            CmdKSearchHit::StageStorageFile {
                plugin_id,
                account_id,
                root,
                path,
                name,
                size,
                ..
            } => {
                self.enqueue_direct_single(
                    DirectSingleReq {
                        plugin_id: Some(plugin_id),
                        account_id,
                        item: PlaceDownloadItem::StorageFile {
                            root,
                            path,
                            name: name.clone(),
                        },
                        display_name: name,
                        size,
                        close_cmdk: true,
                    },
                    window,
                    cx,
                );
            }
            CmdKSearchHit::RemoteGeneric {
                plugin_id,
                plugin_name,
                account_id,
                item,
            } => match &item.open {
                GenericItemOpen::Page { target } | GenericItemOpen::Expand { target } => {
                    let target = target.clone();
                    let title = item.title.clone();
                    let req = StandaloneGenericReq {
                        plugin_id,
                        plugin_name,
                        account_id,
                        target,
                        title,
                    };
                    if self.capabilities.has_places {
                        self.close_cmdk(window, cx);
                        self.single_viewing_stage = true;
                        self.open_standalone_generic_target(req, window, cx);
                        cx.emit(PlacesEvent::SwitchSection(super::WorkspaceSection::Places));
                    } else {
                        self.open_generic_target_in_cmdk(req, window, cx);
                    }
                }
                GenericItemOpen::Download { .. } => {
                    if let Some(dl) = generic_item_to_download(&item) {
                        self.enqueue_direct_single(
                            DirectSingleReq {
                                plugin_id: Some(plugin_id),
                                account_id,
                                item: dl,
                                display_name: item.title.clone(),
                                size: extract_attr_size(&item.attrs),
                                close_cmdk: true,
                            },
                            window,
                            cx,
                        );
                    }
                }
            },
            CmdKSearchHit::RemoteVideo(work) => {
                self.record_current_cmdk_history(cx);
                self.close_cmdk(window, cx);
                cx.emit(PlacesEvent::OpenVideoWork(work));
            }
            CmdKSearchHit::RemoteTorrent(item) => {
                self.record_current_cmdk_history(cx);
                self.enqueue_cmdk_torrent(*item, false, window, cx);
            }
        }
    }

    fn render_cmdk_history_and_favorites(&self, cx: &Context<Self>) -> Option<Div> {
        let has_hist = !self.cmdk.search_history.is_empty();
        let has_favs = !self.cmdk.isolated_favorites.is_empty();
        if !has_hist && !has_favs && self.cmdk.search_history_enabled {
            return None;
        }
        let hist_on = self.cmdk.search_history_enabled;
        let mut container = div().flex().flex_col().gap(px(8.));

        let mut hist_bar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme::ink_3())
                            .child(tr!("搜索历史：", "搜尋歷史：", "History:")),
                    )
                    .children(self.cmdk.search_history.iter().take(8).map(|item| {
                        let q_fill = item.query.clone();
                        let del_id = item.id;
                        div()
                            .h(px(24.))
                            .pl(px(8.))
                            .pr(px(4.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(theme::rule())
                            .bg(theme::wash())
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .text_size(px(11.5))
                            .text_color(theme::ink_2())
                            .child(
                                div()
                                    .id(SharedString::from(format!("cmdk-hist-use-{}", item.id)))
                                    .max_w(px(140.))
                                    .truncate()
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(theme::ink()))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.set_cmdk_input_text(&q_fill, window, cx);
                                        this.on_cmdk_query_changed(q_fill.clone(), window, cx);
                                    }))
                                    .child(item.query.clone()),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("cmdk-hist-del-{}", item.id)))
                                    .px(px(3.))
                                    .rounded(px(4.))
                                    .cursor_pointer()
                                    .text_color(theme::ink_3())
                                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.delete_cmdk_history_item(del_id, cx);
                                    }))
                                    .child("×"),
                            )
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        Button::new(
                            "cmdk-hist-toggle",
                            if hist_on {
                                tr!("记录中", "記錄中", "History On")
                            } else {
                                tr!("已停用历史", "已停用歷史", "History Off")
                            },
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_cmdk_history_enabled(!hist_on, cx);
                        })),
                    )
                    .when(has_hist, |r| {
                        r.child(
                            Button::new(
                                "cmdk-hist-clear",
                                tr!("清空", "清空", "Clear"),
                                Kind::Text,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clear_cmdk_history(cx);
                            })),
                        )
                    }),
            );
        if !has_hist && hist_on {
            hist_bar = hist_bar.child(
                div()
                    .text_size(px(11.3))
                    .text_color(theme::ink_3())
                    .child(tr!("暂无记录", "暫無記錄", "Empty")),
            );
        }
        container = container.child(hist_bar);

        if has_favs {
            container = container.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme::ink_3())
                            .child(tr!("隔离收藏：", "隔離收藏：", "Favorites:")),
                    )
                    .children(self.cmdk.isolated_favorites.iter().take(6).map(|fav| {
                        let fav_click = fav.clone();
                        let fav_del_id = fav.id;
                        div()
                            .h(px(24.))
                            .pl(px(8.))
                            .pr(px(4.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(theme::alpha(theme::accent(), 0.34))
                            .bg(theme::alpha(theme::accent(), 0.10))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .text_size(px(11.5))
                            .text_color(theme::ink())
                            .child(
                                div()
                                    .id(SharedString::from(format!("cmdk-fav-open-{}", fav.id)))
                                    .max_w(px(160.))
                                    .truncate()
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_isolated_favorite(fav_click.clone(), window, cx);
                                    }))
                                    .child(fav.title.clone()),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("cmdk-fav-del-{}", fav.id)))
                                    .px(px(3.))
                                    .rounded(px(4.))
                                    .cursor_pointer()
                                    .text_color(theme::ink_3())
                                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.delete_isolated_favorite(fav_del_id, cx);
                                    }))
                                    .child("×"),
                            )
                    })),
            );
        }

        Some(container)
    }
}
