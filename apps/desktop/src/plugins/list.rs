//! 插件页左栏：搜索框（支持按名字/说明或粘贴网址匹配）、仓库/已安装/有更新三个视图、类型筛选、「从本地目录或 GitHub
//! 安装」入口与插件列表行。

use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use solen_app::plugin::ChannelSelectionError;
use solen_app::{InstallFrom, PluginInfo, PluginSource, PluginState};

use super::text::{self, Category};
use super::{IndexState, PluginItem, PluginsEvent, PluginsView, SIDE, ViewTab};
use crate::format;
use crate::theme;
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size, Toward};

impl PluginsView {
    /// 左栏：`width` 为双栏时的固定宽，单栏时为 None（占满窗口）。
    pub(super) fn render_list(&self, width: Option<f32>, single: bool, cx: &Context<Self>) -> Div {
        let installed_count = self.installed.len();
        let updates_count = self
            .installed
            .iter()
            .filter(|info| info.update.is_some())
            .count();
        let (items, url_match) = self.visible_items(cx);

        let header = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr!("插件", "外掛", "Plugins")),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        Button::new(
                            "plugins-repos",
                            tr!("插件仓库", "外掛儲存庫", "Repositories"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_repos_modal(window, cx);
                        })),
                    )
                    .child(
                        Button::new(
                            "plugins-external",
                            tr!("手动安装", "手動安裝", "Manual install"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_external_modal(window, cx);
                        })),
                    )
                    .child(
                        Button::new(
                            "plugins-refresh",
                            if self.refreshing_index {
                                tr!("检查中…", "檢查中…", "Checking…")
                            } else {
                                tr!("检查更新", "檢查更新", "Check updates")
                            },
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .disabled(self.refreshing_index)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.load_index(true, false, window, cx);
                        })),
                    )
                    .when(single, |right| {
                        right.child(
                            Button::new(
                                "plugins-close-single",
                                tr!("关闭", "關閉", "Close"),
                                Kind::Text,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(PluginsEvent::Dismissed);
                            })),
                        )
                    }),
            );

        let search_row = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        widgets::input_frame()
                            .flex_1()
                            .px(px(8.))
                            .child(Input::new(&self.search).appearance(false)),
                    )
                    .when(!self.search_query.is_empty(), |row| {
                        row.child(
                            Button::new(
                                "plugins-clear-search",
                                tr!("清除", "清除", "Clear"),
                                Kind::Text,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.search_query.clear();
                                    this.search.update(cx, |input, cx| {
                                        input.set_value("", window, cx);
                                    });
                                    cx.notify();
                                },
                            )),
                        )
                    }),
            )
            .when_some(url_match, |box_div, (host, drm)| {
                let text = if drm {
                    tr_format!(
                        "按网址匹配 {host}：该网址受 DRM 保护，不支持下载",
                        "按網址匹配 {host}：該網址受 DRM 保護，不支援下載",
                        "{host} uses DRM. Downloading is unsupported."
                    )
                } else {
                    tr_format!(
                        "按网址匹配 {host}：仅列出支持该网址的插件",
                        "按網址匹配 {host}：僅列出支援該網址的外掛",
                        "Showing plugins that support this URL on {host}"
                    )
                };
                box_div.child(widgets::note(text, drm))
            });

        let tabs = [
            (ViewTab::Repo, tr!("仓库", "儲存庫", "Browse").to_owned()),
            (
                ViewTab::Installed,
                if installed_count > 0 {
                    tr_format!(
                        "已安装 · {installed_count}",
                        "已安裝 · {installed_count}",
                        "Installed · {installed_count}"
                    )
                } else {
                    tr!("已安装", "已安裝", "Installed").to_owned()
                },
            ),
            (
                ViewTab::Updates,
                if updates_count > 0 {
                    tr_format!(
                        "有更新 · {updates_count}",
                        "有更新 · {updates_count}",
                        "Updates · {updates_count}"
                    )
                } else {
                    tr!("有更新", "有更新", "Updates").to_owned()
                },
            ),
        ];
        let tabs_row =
            div()
                .flex_none()
                .flex()
                .flex_wrap()
                .gap(px(8.))
                .children(tabs.into_iter().map(|(tab, label)| {
                    widgets::chip(
                        tab.id(),
                        label,
                        self.tab == tab,
                        Toward::Right,
                        cx.listener(move |this, _, _, cx| {
                            this.tab = tab;
                            cx.notify();
                        }),
                    )
                }));

        let repo_row = (self.tab == ViewTab::Repo && self.repos.len() > 1).then(|| {
            div()
                .flex_none()
                .flex()
                .flex_wrap()
                .gap(px(6.))
                .child(
                    widgets::chip(
                        "repo-filter-all",
                        tr!("全部仓库", "全部儲存庫", "All repositories"),
                        self.repo_filter.is_none(),
                        Toward::Right,
                        cx.listener(|this, _, _, cx| {
                            this.repo_filter = None;
                            cx.notify();
                        }),
                    )
                    .h(px(26.))
                    .px(px(10.))
                    .text_size(px(11.5)),
                )
                .children(self.repos.iter().map(|repo| {
                    let repo_name = repo.repository.clone();
                    let active = self
                        .repo_filter
                        .as_deref()
                        .is_some_and(|filter| filter.eq_ignore_ascii_case(&repo_name));
                    let chip_id = SharedString::from(format!("repo-filter-{repo_name}"));
                    widgets::chip(
                        chip_id,
                        repo_name.clone(),
                        active,
                        Toward::Right,
                        cx.listener(move |this, _, _, cx| {
                            this.repo_filter = Some(repo_name.clone());
                            cx.notify();
                        }),
                    )
                    .h(px(26.))
                    .px(px(10.))
                    .text_size(px(11.5))
                }))
        });

        let category_row = div().flex_none().flex().flex_wrap().gap(px(6.)).children(
            Category::ALL.into_iter().map(|cat| {
                widgets::chip(
                    cat.id(),
                    cat.label(),
                    self.category == cat,
                    Toward::Right,
                    cx.listener(move |this, _, _, cx| {
                        this.category = cat;
                        cx.notify();
                    }),
                )
                .h(px(26.))
                .px(px(10.))
                .text_size(px(11.5))
            }),
        );

        let index_banner = match &self.index {
            IndexState::Loading if self.tab == ViewTab::Repo => Some(
                div()
                    .flex_none()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(CONTROL_RADIUS))
                    .bg(theme::wash())
                    .text_size(px(12.))
                    .text_color(theme::ink_2())
                    .child(tr!(
                        "正在获取插件仓库索引…",
                        "正在獲取外掛儲存庫索引…",
                        "Fetching plugin index…"
                    )),
            ),
            IndexState::Ready(list) if self.tab != ViewTab::Installed => {
                let failed: Vec<(&str, &str)> = list
                    .iter()
                    .filter_map(|entry| {
                        entry
                            .result
                            .as_ref()
                            .err()
                            .map(|reason| (entry.repo.repository.as_str(), reason.as_str()))
                    })
                    .collect();
                if failed.is_empty() {
                    None
                } else {
                    let message = if failed.len() == 1 {
                        tr_format!(
                            "无法获取 {} 的索引：{}",
                            "無法獲取 {} 的索引：{}",
                            "Could not fetch the index for {}. {}",
                            failed[0].0,
                            failed[0].1
                        )
                    } else {
                        let names = failed
                            .iter()
                            .map(|(repo, _)| *repo)
                            .collect::<Vec<_>>()
                            .join(tr!("、", "、", ", "));
                        tr_format!(
                            "{} 个插件仓库索引获取失败（{names}）",
                            "{} 個外掛儲存庫索引獲取失敗（{names}）",
                            "Failed to fetch {} indexes ({names})",
                            failed.len()
                        )
                    };
                    Some(
                        div()
                            .flex_none()
                            .px(px(12.))
                            .py(px(10.))
                            .rounded(px(CONTROL_RADIUS))
                            .bg(theme::alpha(theme::warn(), 0.08))
                            .border_1()
                            .border_color(theme::alpha(theme::warn(), 0.35))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.))
                                    .line_height(px(18.))
                                    .text_color(theme::warn())
                                    .child(message),
                            )
                            .child(
                                Button::new(
                                    "plugins-retry-index",
                                    tr!("重试", "重試", "Retry"),
                                    Kind::Warn,
                                )
                                .size(Size::Small)
                                .disabled(self.refreshing_index)
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.load_index(true, false, window, cx);
                                    },
                                )),
                            ),
                    )
                }
            }
            _ => None,
        };

        let list_body: AnyElement = if items.is_empty() {
            let empty_text = if !self.search_query.trim().is_empty() {
                tr!(
                    "没有找到匹配的插件",
                    "沒有找到匹配的外掛",
                    "No matching plugins"
                )
            } else {
                match self.tab {
                    ViewTab::Repo => match &self.index {
                        IndexState::Loading => {
                            tr!("正在加载插件列表…", "正在載入外掛清單…", "Loading plugins…")
                        }
                        IndexState::Ready(list)
                            if !list.is_empty()
                                && list.iter().all(|entry| entry.result.is_err()) =>
                        {
                            tr!(
                                "插件仓库索引暂不可用，可切换到「已安装」管理本机插件",
                                "外掛儲存庫索引暫不可用，可切換到「已安裝」管理本機外掛",
                                "Index unavailable. Open Installed to manage local plugins."
                            )
                        }
                        IndexState::Ready(_) => tr!(
                            "当前筛选下没有插件",
                            "目前篩選下沒有外掛",
                            "No plugins match these filters"
                        ),
                    },
                    ViewTab::Installed => tr!(
                        "尚未安装任何插件",
                        "尚未安裝任何外掛",
                        "No plugins installed"
                    ),
                    ViewTab::Updates => tr!(
                        "已安装的插件均为最新版本",
                        "已安裝的外掛均為最新版本",
                        "All plugins are up to date"
                    ),
                }
            };
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .px(px(16.))
                .text_size(px(13.))
                .text_color(theme::ink_3())
                .child(empty_text)
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .pr(px(6.))
                .pb(px(16.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .children(
                    items
                        .into_iter()
                        .map(|item| self.render_row(item, single, cx)),
                )
                .overflow_y_scrollbar()
                .id(("plugins-list", self.tab as usize))
                .into_any_element()
        };

        let mut column = div()
            .min_h_0()
            .pt(px(20.))
            .pl(px(SIDE))
            .pr(px(if single { SIDE } else { 14. }))
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(header)
            .child(search_row)
            .child(tabs_row)
            .children(repo_row)
            .child(category_row)
            .children(index_banner)
            .child(list_body);
        column = match width {
            Some(w) => column.w(px(w)).flex_none(),
            None => column.flex_1().min_w_0(),
        };
        column
    }

    /// 列表中的单个插件行。
    fn render_row(&self, item: PluginItem<'_>, single: bool, cx: &Context<Self>) -> Div {
        let selected = self.selected.as_ref().is_some_and(|sel| {
            sel.id == item.id
                && match (sel.repository.as_deref(), item.repository) {
                    (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                    (None, _) => !item.installed_elsewhere,
                    (Some(_), None) => false,
                }
        });
        let id = item.id.to_owned();
        let row_key = match item.repository {
            Some(repo) => format!("{id}@{repo}"),
            None => id.clone(),
        };
        let current_channel = item.installed.and_then(|info| match &info.source {
            Some(PluginSource::Repo { channel, .. }) => Some(channel.as_str()),
            _ => None,
        });
        let channel_selection = item.listing.map(|l| {
            let channel = current_channel.unwrap_or(&l.default_channel);
            l.select_release(channel, &self.host_compat)
        });
        let selected_release = channel_selection
            .as_ref()
            .and_then(|res| res.as_ref().ok())
            .copied();
        let incompatible = matches!(
            channel_selection,
            Some(Err(ChannelSelectionError::Incompatible { .. }))
        );
        let version = row_version(&item, &self.host_compat);
        let description = item
            .installed
            .and_then(|info| {
                info.description_i18n
                    .get(crate::i18n::current().tag())
                    .or(info.description.as_deref())
            })
            .or_else(|| {
                item.listing.and_then(|listing| {
                    let (desc, i18n) = selected_release.map_or(
                        (listing.description.as_deref(), &listing.description_i18n),
                        |r| r.display_description(listing),
                    );
                    i18n.get(crate::i18n::current().tag()).or(desc)
                })
            });
        let provides = item
            .installed
            .and_then(|info| info.provides.as_ref())
            .or_else(|| selected_release.and_then(|r| r.provides.as_ref()));
        let ops = item
            .installed
            .filter(|info| !info.ops.is_empty())
            .map(|info| info.ops.as_slice())
            .or_else(|| selected_release.map(|r| r.ops.as_slice()))
            .or_else(|| item.listing.map(|listing| listing.ops.as_slice()))
            .unwrap_or(&[]);
        let author = item
            .installed
            .and_then(|info| info.author.as_deref())
            .or_else(|| {
                item.listing.and_then(|listing| {
                    selected_release
                        .and_then(|r| r.display_author(listing))
                        .or(listing.author.as_deref())
                })
            });
        let (hosts_count, any_host) = if let Some(info) = item.installed
            && (!info.hosts.is_empty() || info.any_host)
        {
            (text::visible_hosts(&info.hosts).len(), info.any_host)
        } else if let Some(release) = selected_release {
            let (hosts, any_host) = text::claims_hosts(&release.claims);
            (hosts.len(), any_host)
        } else if let Some(listing) = item.listing {
            let (hosts, any_host) = text::listing_hosts(listing);
            (hosts.len(), any_host)
        } else {
            (0, false)
        };

        let mut meta_parts: Vec<String> = Vec::new();
        if let Some(repo) = item.repository
            && (self.repos.len() > 1 || !repo.eq_ignore_ascii_case(solen_app::DEFAULT_REPOSITORY))
        {
            meta_parts.push(repo.to_owned());
        }
        let caps_str = text::capabilities_summary(provides, ops);
        if caps_str != "—" {
            meta_parts.push(caps_str);
        }
        if let Some(hosts_str) = text::hosts_summary(hosts_count, any_host) {
            meta_parts.push(hosts_str);
        }
        if let Some(author) = author {
            meta_parts.push(author.to_owned());
        }

        let status_badge = item.installed.and_then(status_tag).or_else(|| {
            if item.installed_elsewhere {
                Some((
                    tr!("已装自其他来源", "已裝自其他來源", "From another source"),
                    false,
                ))
            } else if item.installed.is_none() && incompatible {
                Some((tr!("不兼容", "不相容", "Incompatible"), true))
            } else {
                None
            }
        });
        let action = self.render_row_action(&item, &row_key, incompatible, cx);

        let click_id = id;
        let click_repo = item.repository.map(str::to_owned);
        let key_id = click_id.clone();
        let key_repo = click_repo.clone();
        let row = div()
            .id(SharedString::from(format!("plugin-row-{row_key}")))
            .w_full()
            .px(px(12.))
            .py(px(10.))
            .rounded(px(CONTROL_RADIUS))
            .flex()
            .items_center()
            .gap(px(12.))
            .cursor_pointer()
            .key_context(widgets::CONTROL_CONTEXT)
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .on_click(cx.listener(move |this, _, window, cx| {
                if single {
                    this.single_viewing = true;
                }
                this.pick_selected(click_id.clone(), click_repo.clone(), window, cx);
            }))
            .on_key_down(cx.listener(move |this, event, window, cx| {
                if widgets::is_keyboard_activate(event) {
                    cx.stop_propagation();
                    if single {
                        this.single_viewing = true;
                    }
                    this.pick_selected(key_id.clone(), key_repo.clone(), window, cx);
                }
            }))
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
                            .items_baseline()
                            .gap(px(8.))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::ink())
                                    .child(item.name.to_owned()),
                            )
                            .when_some(version, |line, ver| {
                                line.child(
                                    widgets::mono(div())
                                        .flex_none()
                                        .text_size(px(11.5))
                                        .text_color(theme::ink_3())
                                        .child(ver),
                                )
                            })
                            .when_some(status_badge, |line, (label, warn)| {
                                line.child(
                                    div()
                                        .flex_none()
                                        .text_size(px(11.))
                                        .text_color(if warn {
                                            theme::warn()
                                        } else {
                                            theme::ink_3()
                                        })
                                        .child(label),
                                )
                            }),
                    )
                    .when_some(description, |col, desc| {
                        col.child(
                            div()
                                .line_clamp(2)
                                .line_height(px(17.))
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .child(desc.to_owned()),
                        )
                    })
                    .when(!meta_parts.is_empty(), |col| {
                        col.child(
                            div()
                                .truncate()
                                .text_size(px(11.))
                                .text_color(theme::ink_3())
                                .child(meta_parts.join(" · ")),
                        )
                    }),
            )
            .child(action);

        let styled = if selected {
            widgets::lit(row, Toward::Right, theme::accent())
        } else {
            row.border_1()
                .border_color(gpui_kit::transparent_black())
                .hover(|s| s.bg(theme::wash()))
        };
        div().child(styled)
    }

    /// 列表行右侧的操作按钮或状态文字。
    fn render_row_action(
        &self,
        item: &PluginItem<'_>,
        row_key: &str,
        incompatible: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = item.id.to_owned();
        let inspecting = self
            .inspecting
            .as_ref()
            .is_some_and(|(tag, _)| tag == item.id);
        if inspecting {
            return div()
                .flex_none()
                .text_size(px(11.5))
                .text_color(theme::ink_3())
                .child(tr!("正在检查…", "正在檢查…", "Checking…"))
                .into_any_element();
        }
        if let Some(info) = item.installed {
            match &info.state {
                PluginState::Installing(progress) | PluginState::Updating(progress) => {
                    let cancel_id = id.clone();
                    return div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .max_w(px(120.))
                                .truncate()
                                .text_size(px(11.))
                                .text_color(theme::accent())
                                .child(format::plugin_install(progress)),
                        )
                        .child(
                            Button::new(
                                SharedString::from(format!("row-cancel-{row_key}")),
                                tr!("取消", "取消", "Cancel"),
                                Kind::Text,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.tasks.read(cx).service().cancel_plugin_job(&cancel_id);
                                },
                            )),
                        )
                        .into_any_element();
                }
                PluginState::Broken(_) | PluginState::Failed(_) | PluginState::Pending => {
                    let action_id = id.clone();
                    let from = repo_install_from(&id, info, item.repository, item.listing);
                    let repair_incompat = incompatible && matches!(from, InstallFrom::Repo { .. });
                    let label = if repair_incompat {
                        tr!("不兼容", "不相容", "Incompatible")
                    } else if matches!(info.state, PluginState::Broken(_)) {
                        tr!("重装", "重裝", "Reinstall")
                    } else {
                        tr!("安装", "安裝", "Install")
                    };
                    return Button::new(
                        SharedString::from(format!("row-repair-{row_key}")),
                        label,
                        Kind::Warn,
                    )
                    .size(Size::Small)
                    .disabled(repair_incompat)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.begin_install(action_id.clone(), from.clone(), window, cx);
                    }))
                    .into_any_element();
                }
                PluginState::Ready | PluginState::UpdateFailed(_) => {
                    if info.update.is_some() {
                        let update_id = id.clone();
                        return Button::new(
                            SharedString::from(format!("row-update-{row_key}")),
                            tr!("更新", "更新", "Update"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.begin_update(update_id.clone(), window, cx);
                        }))
                        .into_any_element();
                    }
                    let text = if info.enabled {
                        tr!("已安装", "已安裝", "Installed")
                    } else {
                        tr!("已停用", "已停用", "Disabled")
                    };
                    return div()
                        .flex_none()
                        .text_size(px(12.))
                        .text_color(theme::ink_3())
                        .child(text)
                        .into_any_element();
                }
            }
        }
        if incompatible {
            return div()
                .flex_none()
                .text_size(px(12.))
                .text_color(theme::ink_3())
                .child(tr!("不兼容", "不相容", "Incompatible"))
                .into_any_element();
        }
        let install_id = id.clone();
        let from = InstallFrom::Repo {
            repository: item.repository.map(str::to_owned),
            id,
            channel: None,
        };
        let (label, kind) = if item.installed_elsewhere {
            (tr!("替换安装", "替換安裝", "Replace"), Kind::Secondary)
        } else {
            (tr!("安装", "安裝", "Install"), Kind::Primary)
        };
        Button::new(
            SharedString::from(format!("row-install-{row_key}")),
            label,
            kind,
        )
        .size(Size::Small)
        .on_click(cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            this.begin_install(install_id.clone(), from.clone(), window, cx);
        }))
        .into_any_element()
    }
}

fn row_version(item: &PluginItem<'_>, host: &solen_app::plugin::HostCompat) -> Option<String> {
    if let Some(ver) = item.installed.and_then(|info| info.version.as_ref()) {
        return Some(ver.clone());
    }
    item.listing.and_then(|listing| {
        listing
            .default_release(host)
            .ok()
            .or_else(|| {
                listing
                    .releases(&listing.default_channel)
                    .and_then(|list| list.first())
            })
            .map(|release| release.version.clone())
    })
}

fn status_tag(info: &PluginInfo) -> Option<(&'static str, bool)> {
    match &info.state {
        PluginState::Broken(_) => Some((tr!("已损坏", "已損壞", "Broken"), true)),
        PluginState::Failed(_) => Some((tr!("安装失败", "安裝失敗", "Install failed"), true)),
        PluginState::UpdateFailed(_) => Some((tr!("更新失败", "更新失敗", "Update failed"), true)),
        PluginState::Pending => Some((tr!("待安装", "待安裝", "Pending"), true)),
        PluginState::Ready if !info.enabled => Some((tr!("已停用", "已停用", "Disabled"), false)),
        PluginState::Ready | PluginState::Installing(_) | PluginState::Updating(_) => None,
    }
}

pub(super) fn repo_install_from(
    id: &str,
    info: &PluginInfo,
    fallback_repo: Option<&str>,
    listing: Option<&solen_app::plugin::Listing>,
) -> InstallFrom {
    match &info.source {
        Some(solen_app::PluginSource::Repo {
            repository,
            channel,
        }) => InstallFrom::Repo {
            repository: Some(repository.clone()),
            id: id.to_owned(),
            channel: Some(channel.clone()),
        },
        Some(solen_app::PluginSource::GitHub {
            repository,
            tag,
            path,
        }) => InstallFrom::GitHub {
            repository: repository.clone(),
            tag: tag.clone(),
            path: path.clone(),
        },
        Some(solen_app::PluginSource::Local { dir }) => InstallFrom::Local(dir.clone()),
        None => InstallFrom::Repo {
            repository: fallback_repo.map(str::to_owned),
            id: id.to_owned(),
            channel: listing.map(|l| l.default_channel.clone()),
        },
    }
}
