//! 插件页右栏：选中插件的详情（标题与来源元信息、安装/更新进度、操作栏、渠道与自动更新、一句说明、四格读数、
//! 通用设置项、支持的网站与重合主机切换、安全 README 渲染与版本记录）。

use std::collections::BTreeSet;

use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, IntoElement, ParentElement as _, SharedString,
    Styled as _, div, px,
};
use solen_app::plugin::{
    ChannelSelectionError, HostPattern, IncompatReason, Listing, Op, Release, SettingKind,
};
use solen_app::{
    InstallFrom, PluginAccountInfo, PluginAccountState, PluginFlowPhase, PluginInfo, PluginSource,
    PluginState, SettingValue, SiteChoice,
};

use super::list::repo_install_from;
use super::{
    ActiveDetailFlow, COLUMN_GAP, ChoiceState, PluginsEvent, PluginsView, ReadmeState, SIDE,
    SelectedPlugin, readme, text,
};
use crate::format;
use crate::plugin_ui::{self, FlowCallbacks, FlowKind};
use crate::theme;
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size, Stat, Toward};

/// 「支持的网站」默认最多展示多少条非重合主机（超出可一键展开）。
const HOSTS_COLLAPSED: usize = 24;

/// 详情页操作栏渲染上下文。
struct DetailActions<'a> {
    id: &'a str,
    installed: Option<&'a PluginInfo>,
    installed_elsewhere: bool,
    listing_repo: Option<&'a str>,
    listing: Option<&'a Listing>,
    incompatible: bool,
}

impl PluginsView {
    /// 右栏详情。
    pub(super) fn render_detail(&self, single: bool, cx: &Context<Self>) -> Div {
        let head_bar = div()
            .flex_none()
            .px(px(if single { SIDE } else { COLUMN_GAP }))
            .pt(px(20.))
            .pb(px(12.))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .when(single, |left| {
                        left.child(
                            Button::new(
                                "plugins-back",
                                tr!("‹ 插件", "‹ 外掛", "‹ Plugins"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.single_viewing = false;
                                cx.notify();
                            })),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        Button::new("close-plugins", tr!("关闭", "關閉", "Close"), Kind::Text)
                            .size(Size::Small)
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(PluginsEvent::Dismissed);
                            })),
                    )
                    .child(widgets::kbd("Esc")),
            );

        let Some(sel) = self.selected.clone() else {
            return div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .child(head_bar)
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(13.))
                        .text_color(theme::ink_3())
                        .child(tr!(
                            "在左侧选择一个插件查看详情",
                            "在左側選擇一個外掛查看詳情",
                            "Select a plugin to see its details"
                        )),
                );
        };
        let selected_id = sel.id.as_str();

        if let Some(active) = &self.active_flow
            && active.plugin_id == selected_id
        {
            return self.render_detail_flow(active, single, cx);
        }

        let listing_hit = self.listing_for(selected_id, sel.repository.as_deref());
        let listing_repo = listing_hit.map(|(repo, _)| repo);
        let listing = listing_hit.map(|(_, l)| l);
        let (installed, installed_elsewhere) = self.split_installed(&sel);
        if installed.is_none() && listing.is_none() {
            let empty_msg = match &self.index {
                super::IndexState::Loading => tr_format!(
                    "正在加载插件 {selected_id} 的信息…",
                    "正在載入外掛 {selected_id} 的資訊…",
                    "Loading {selected_id}…"
                ),
                super::IndexState::Ready(_) if self.refreshing_index => tr_format!(
                    "正在加载插件 {selected_id} 的信息…",
                    "正在載入外掛 {selected_id} 的資訊…",
                    "Loading {selected_id}…"
                ),
                super::IndexState::Ready(list) => {
                    let failed_reason = sel.repository.as_deref().and_then(|target| {
                        list.iter()
                            .find(|entry| entry.repo.repository.eq_ignore_ascii_case(target))
                            .and_then(|entry| entry.result.as_ref().err())
                    });
                    if let Some(reason) = failed_reason {
                        tr_format!(
                            "无法加载插件 {selected_id}：{reason}",
                            "無法載入外掛 {selected_id}：{reason}",
                            "Could not load {selected_id}. {reason}"
                        )
                    } else {
                        tr_format!(
                            "未找到插件 {selected_id}",
                            "未找到外掛 {selected_id}",
                            "Plugin {selected_id} not found"
                        )
                    }
                }
            };
            return div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .child(head_bar)
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .px(px(24.))
                        .text_size(px(13.))
                        .text_color(theme::ink_3())
                        .child(empty_msg),
                );
        }

        let current_channel = installed.and_then(|info| match &info.source {
            Some(PluginSource::Repo { channel, .. }) => Some(channel.as_str()),
            _ => None,
        });
        let channel_selection = listing.map(|l| {
            let channel = current_channel.unwrap_or(&l.default_channel);
            l.select_release(channel, &self.host_compat)
        });
        let active_release = channel_selection
            .as_ref()
            .and_then(|res| res.as_ref().ok())
            .copied();
        let channel_incompat = channel_selection.as_ref().and_then(|res| match res {
            Err(ChannelSelectionError::Incompatible {
                latest_version,
                reason,
            }) => Some((latest_version.as_str(), reason)),
            _ => None,
        });
        let latest_channel_release = listing.and_then(|l| {
            let channel = current_channel.unwrap_or(&l.default_channel);
            l.releases(channel).and_then(|list| list.first())
        });
        let newer_incompat: Option<(&str, IncompatReason)> =
            match (active_release, latest_channel_release) {
                (Some(chosen), Some(latest)) if latest.version != chosen.version => latest
                    .check_compat(&self.host_compat)
                    .err()
                    .map(|reason| (latest.version.as_str(), reason)),
                _ => None,
            };

        let name = installed
            .map(|info| crate::i18n::plugin(&info.name, &info.name_i18n))
            .or_else(|| {
                listing.map(|l| {
                    let (n, i18n) = active_release
                        .map_or((l.name.as_str(), &l.name_i18n), |r| r.display_name(l));
                    crate::i18n::plugin(n, i18n)
                })
            })
            .unwrap_or(selected_id);
        let author = installed
            .and_then(|info| info.author.as_deref())
            .or_else(|| {
                listing.and_then(|l| {
                    active_release
                        .and_then(|r| r.display_author(l))
                        .or(l.author.as_deref())
                })
            });
        let description = installed
            .and_then(|info| {
                info.description_i18n
                    .get(crate::i18n::current().tag())
                    .or(info.description.as_deref())
            })
            .or_else(|| {
                listing.and_then(|l| {
                    let (desc, i18n) = active_release
                        .map_or((l.description.as_deref(), &l.description_i18n), |r| {
                            r.display_description(l)
                        });
                    i18n.get(crate::i18n::current().tag()).or(desc)
                })
            });
        let follow = installed
            .and_then(|info| info.follow.as_deref())
            .or_else(|| {
                active_release
                    .and_then(|r| r.follow.as_deref())
                    .or_else(|| listing.and_then(|l| l.follow.as_deref()))
            });

        let version = installed
            .and_then(|info| info.version.as_deref())
            .or_else(|| active_release.map(|r| r.version.as_str()))
            .or_else(|| latest_channel_release.map(|r| r.version.as_str()));
        let commit = installed
            .and_then(|info| info.commit.as_deref())
            .or_else(|| active_release.map(|r| r.commit.as_str()))
            .or_else(|| latest_channel_release.map(|r| r.commit.as_str()));
        let source_text = installed
            .and_then(|info| info.source.as_ref().map(text::source_label))
            .or_else(|| {
                listing_repo.map(|repo| {
                    tr_format!("插件仓库 {repo}", "外掛儲存庫 {repo}", "Repository {repo}")
                })
            });

        let mut subtitle: Vec<String> = Vec::new();
        if let Some(author) = author {
            subtitle.push(author.to_owned());
        }
        if let Some(source) = source_text {
            subtitle.push(source);
        }
        if let Some(ver) = version {
            subtitle.push(format!("v{ver}"));
        }
        if let Some(commit) = commit {
            subtitle.push(text::short_commit(commit).to_owned());
        }

        let provides = installed
            .and_then(|info| info.provides.as_ref())
            .or_else(|| active_release.and_then(|r| r.provides.as_ref()))
            .or_else(|| latest_channel_release.and_then(|r| r.provides.as_ref()));
        let ops = installed
            .filter(|info| !info.ops.is_empty())
            .map(|info| info.ops.as_slice())
            .or_else(|| active_release.map(|r| r.ops.as_slice()))
            .or_else(|| listing.map(|l| l.ops.as_slice()))
            .unwrap_or(&[]);
        let permissions = installed
            .filter(|info| !info.permissions.is_empty() || info.version.is_some())
            .map(|info| info.permissions.as_slice())
            .or_else(|| active_release.map(|r| r.permissions.as_slice()))
            .or_else(|| listing.map(|l| l.permissions.as_slice()))
            .unwrap_or(&[]);
        let isolation = installed
            .and_then(|info| info.isolation)
            .unwrap_or_else(|| self.tasks.read(cx).service().plugin_isolation(permissions));
        let updated_at = active_release
            .or(latest_channel_release)
            .map_or(0, |r| r.updated_at);

        let stats_cells = vec![
            Stat::text(
                tr!("能力", "能力", "Capabilities"),
                text::capabilities_summary(provides, ops),
            )
            .wrap(),
            Stat::text(
                tr!("更新于", "更新於", "Updated"),
                text::updated_label(updated_at),
            )
            .wrap(),
            Stat::text(
                tr!("运行", "執行", "Isolation"),
                crate::i18n::isolation(isolation),
            )
            .wrap(),
            Stat::text(
                tr!("权限", "權限", "Access"),
                text::permissions_summary(permissions),
            )
            .wrap(),
        ];

        let mut sections: Vec<AnyElement> = Vec::new();

        // 标题与副标题
        sections.push(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px(22.))
                        .line_height(px(28.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(name.to_owned()),
                )
                .when(!subtitle.is_empty(), |col| {
                    col.child(
                        widgets::mono(div())
                            .text_size(px(12.))
                            .text_color(theme::ink_2())
                            .child(subtitle.join(" · ")),
                    )
                })
                .into_any_element(),
        );

        // 状态与错误提示条
        if let Some(other) = installed_elsewhere {
            let other_source = other
                .source
                .as_ref()
                .map(text::source_label)
                .unwrap_or_else(|| tr!("其他来源", "其他來源", "Other source").to_owned());
            let jump_id = selected_id.to_owned();
            let jump_repo = match &other.source {
                Some(PluginSource::Repo { repository, .. }) => Some(repository.clone()),
                _ => None,
            };
            sections.push(
                div()
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(px(CONTROL_RADIUS))
                    .bg(theme::wash())
                    .border_1()
                    .border_color(theme::rule())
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
                            .text_color(theme::ink_2())
                            .child(tr_format!("本机已安装同名插件（来源：{other_source}）；从当前仓库安装将替换已安装版本。", "本機已安裝同名外掛（來源：{other_source}）；從目前儲存庫安裝將替換已安裝版本。", "A plugin with this ID is installed from {other_source}. Installing from this repository will replace it."
                            )),
                    )
                    .child(
                        Button::new("detail-view-installed", tr!("查看已安装", "查看已安裝", "View installed"), Kind::Secondary)
                            .size(Size::Small)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.pick_selected(jump_id.clone(), jump_repo.clone(), window, cx);
                            })),
                    )
                    .into_any_element(),
            );
        }
        if let Some(banner) = self.render_status_banner(
            selected_id,
            installed,
            follow,
            channel_incompat,
            newer_incompat.as_ref(),
            cx,
        ) {
            sections.push(banner.into_any_element());
        }
        if let Some(error) = &self.detail_error {
            sections.push(widgets::error_text(error.clone()).into_any_element());
        }

        // 操作栏
        sections.push(
            self.render_actions_bar(
                DetailActions {
                    id: selected_id,
                    installed,
                    installed_elsewhere: installed_elsewhere.is_some(),
                    listing_repo,
                    listing,
                    incompatible: channel_incompat.is_some(),
                },
                cx,
            )
            .into_any_element(),
        );

        // 渠道与自动更新（已装且来自仓库时）
        if let Some(info) = installed
            && matches!(info.source, Some(PluginSource::Repo { .. }))
        {
            sections.push(
                self.render_channel_and_auto(selected_id, info, listing, cx)
                    .into_any_element(),
            );
        }

        // 账号与浏览入口（稿 L1：已安装且清单声明了 login 或 browse）
        if let Some(info) = installed
            && info.version.is_some()
            && let Some(l1) = self.render_accounts_and_browse_section(selected_id, info, cx)
        {
            sections.push(l1.into_any_element());
        }

        // 一句说明
        if let Some(desc) = description {
            sections.push(
                div()
                    .text_size(px(13.5))
                    .line_height(px(21.))
                    .text_color(theme::ink())
                    .child(desc.to_owned())
                    .into_any_element(),
            );
        }

        // 四格读数
        sections.push(
            div()
                .pt(px(14.))
                .border_t_1()
                .border_color(theme::rule())
                .child(widgets::stats(stats_cells, if single { 2 } else { 4 }))
                .into_any_element(),
        );

        // 设置区（若从任务失败页「打开插件设置」跳转过来，置顶于四格读数下方并高亮外框）
        let settings_focused = self.focus_settings_for.as_deref() == Some(selected_id);
        let settings_section = installed
            .filter(|info| !info.settings.is_empty())
            .map(|info| self.render_settings_section(selected_id, info, settings_focused, cx));
        let mut deferred_settings = None;
        if let Some(section) = settings_section {
            if settings_focused {
                sections.push(section.into_any_element());
            } else {
                deferred_settings = Some(section);
            }
        }

        // 支持的网站（含重合主机直接切换）
        sections.push(
            self.render_hosts_section(selected_id, installed, listing, active_release, cx)
                .into_any_element(),
        );

        // 非聚焦模式下的设置区（放在网站之后、说明之前，便于管理）
        if let Some(section) = deferred_settings {
            sections.push(section.into_any_element());
        }

        // 说明（README）
        sections.push(self.render_readme_section(&sel, cx).into_any_element());

        // 版本记录
        if let Some(listing) = listing
            && !listing.history.is_empty()
        {
            sections.push(render_history_section(listing).into_any_element());
        }

        let scroll_id = match sel.repository.as_deref() {
            Some(repo) => format!("plugin-detail-{selected_id}@{repo}"),
            None => format!("plugin-detail-{selected_id}"),
        };
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(head_bar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px(px(if single { SIDE } else { COLUMN_GAP }))
                    .pb(px(32.))
                    .flex()
                    .flex_col()
                    .gap(px(20.))
                    .children(sections)
                    .overflow_y_scrollbar()
                    .id(SharedString::from(scroll_id)),
            )
    }

    /// 详情顶部的安装进度、失败/损坏提示、兼容要求提示与跟随上游声明。
    fn render_status_banner(
        &self,
        id: &str,
        installed: Option<&PluginInfo>,
        follow: Option<&str>,
        channel_incompat: Option<(&str, &IncompatReason)>,
        newer_incompat: Option<&(&str, IncompatReason)>,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let mut lines: Vec<AnyElement> = Vec::new();
        if let Some(info) = installed {
            match &info.state {
                PluginState::Installing(progress) | PluginState::Updating(progress) => {
                    let cancel_id = id.to_owned();
                    lines.push(
                        div()
                            .px(px(12.))
                            .py(px(10.))
                            .rounded(px(CONTROL_RADIUS))
                            .bg(theme::wash())
                            .border_1()
                            .border_color(theme::rule())
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.5))
                                    .text_color(theme::accent())
                                    .child(format::plugin_install(progress)),
                            )
                            .child(
                                Button::new(
                                    "detail-cancel-job",
                                    tr!("取消", "取消", "Cancel"),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.tasks.read(cx).service().cancel_plugin_job(&cancel_id);
                                    },
                                )),
                            )
                            .into_any_element(),
                    );
                }
                PluginState::Pending => {
                    lines.push(
                        widgets::note(
                            tr!("该插件从旧版本数据迁移而来，等待从插件仓库安装。点击下方「安装」立即补装。", "該外掛從舊版本資料遷移而來，等待從外掛儲存庫安裝。按一下下方「安裝」立即補裝。", "This plugin was migrated from an earlier version. Select Install to get it from the repository."),
                            true,
                        )
                        .into_any_element(),
                    );
                }
                PluginState::Failed(reason) => {
                    lines.push(
                        widgets::note(
                            tr_format!(
                                "上次安装失败：{reason}",
                                "上次安裝失敗：{reason}",
                                "Last installation failed. {reason}"
                            ),
                            true,
                        )
                        .into_any_element(),
                    );
                }
                PluginState::UpdateFailed(reason) => {
                    lines.push(
                        widgets::note(
                            tr_format!(
                                "上次更新失败（当前版本照常可用）：{reason}",
                                "上次更新失敗（目前版本照常可用）：{reason}",
                                "Last update failed. The installed version still works. {reason}"
                            ),
                            true,
                        )
                        .into_any_element(),
                    );
                }
                PluginState::Broken(reason) => {
                    lines.push(
                        widgets::note(
                            tr_format!(
                                "插件无法运行，需要重新安装：{reason}",
                                "外掛無法執行，需要重新安裝：{reason}",
                                "This plugin cannot run. Reinstall it. {reason}"
                            ),
                            true,
                        )
                        .into_any_element(),
                    );
                }
                PluginState::Ready => {}
            }
        }
        if let Some((latest_ver, reason)) = channel_incompat {
            let detail = crate::i18n::incompat_reason(reason);
            let msg = if installed.is_some() {
                tr_format!(
                    "当前渠道暂无兼容此版本 Solen 的安装包（最新 v{latest_ver}：{detail}），已保留当前版本。",
                    "目前渠道暫無相容此版本 Solen 的安裝套件（最新 v{latest_ver}：{detail}），已保留目前版本。",
                    "No compatible package is available on this channel (latest v{latest_ver}: {detail}). The installed version is kept."
                )
            } else {
                tr_format!(
                    "当前版本 Solen 无法安装此插件（v{latest_ver}：{detail}）。",
                    "目前版本 Solen 無法安裝此外掛（v{latest_ver}：{detail}）。",
                    "Cannot install on this version of Solen (v{latest_ver}: {detail})."
                )
            };
            lines.push(widgets::note(msg, true).into_any_element());
        } else if let Some((latest_ver, reason)) = newer_incompat {
            let detail = crate::i18n::incompat_reason(reason);
            lines.push(
                widgets::note(
                    tr_format!(
                        "该渠道已有更新版本 v{latest_ver}（{detail}），当前仅安装或更新到兼容版本。",
                        "該渠道已有更新版本 v{latest_ver}（{detail}），目前僅安裝或更新到相容版本。",
                        "A newer release v{latest_ver} exists on this channel ({detail}). Only compatible releases are selected."
                    ),
                    false,
                )
                .into_any_element(),
            );
        }
        if let Some(pkg) = follow {
            lines.push(
                widgets::note(
                    tr_format!("跟随上游包 {pkg} 自动发版，新版本不经仓库维护者逐版审阅。", "跟隨上游包 {pkg} 自動發版，新版本不經儲存庫維護者逐版審閱。", "Updates follow {pkg} automatically without individual review by repository maintainers."),
                    false,
                )
                .into_any_element(),
            );
        }
        if lines.is_empty() {
            None
        } else {
            Some(div().flex().flex_col().gap(px(8.)).children(lines))
        }
    }

    /// 详情操作按钮一行。
    fn render_actions_bar(&self, ctx: DetailActions<'_>, cx: &Context<Self>) -> Div {
        let DetailActions {
            id,
            installed,
            installed_elsewhere,
            listing_repo,
            listing,
            incompatible,
        } = ctx;
        let mut buttons: Vec<AnyElement> = Vec::new();
        let inspecting = self.inspecting.as_ref().is_some_and(|(tag, _)| tag == id);
        let pid = id.to_owned();

        match installed {
            None => {
                let install_id = pid.clone();
                let from = InstallFrom::Repo {
                    repository: listing_repo.map(str::to_owned),
                    id: pid.clone(),
                    channel: None,
                };
                let label = if inspecting {
                    tr!("正在检查…", "正在檢查…", "Checking…")
                } else if incompatible {
                    tr!("当前版本不兼容", "目前版本不相容", "Incompatible")
                } else if installed_elsewhere {
                    tr!("从此仓库安装", "從此儲存庫安裝", "Install from here")
                } else {
                    tr!("安装", "安裝", "Install")
                };
                buttons.push(
                    Button::new("detail-install", label, Kind::Primary)
                        .disabled(inspecting || incompatible)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.begin_install(install_id.clone(), from.clone(), window, cx);
                        }))
                        .into_any_element(),
                );
            }
            Some(info) => {
                let busy = info.state.busy() || inspecting;
                let has_version = info.version.is_some();

                if !has_version || matches!(info.state, PluginState::Broken(_)) {
                    let action_id = pid.clone();
                    let from = repo_install_from(id, info, listing_repo, listing);
                    let repair_incompat = incompatible && matches!(from, InstallFrom::Repo { .. });
                    let label = if repair_incompat {
                        tr!("当前版本不兼容", "目前版本不相容", "Incompatible")
                    } else if matches!(info.state, PluginState::Broken(_)) {
                        tr!("重新安装", "重新安裝", "Reinstall")
                    } else {
                        tr!("安装", "安裝", "Install")
                    };
                    buttons.push(
                        Button::new(
                            "detail-repair",
                            if inspecting {
                                tr!("正在检查…", "正在檢查…", "Checking…")
                            } else {
                                label
                            },
                            Kind::Warn,
                        )
                        .disabled(busy || repair_incompat)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.begin_install(action_id.clone(), from.clone(), window, cx);
                        }))
                        .into_any_element(),
                    );
                } else if let Some(avail) = &info.update {
                    let update_id = pid.clone();
                    buttons.push(
                        Button::new(
                            "detail-update",
                            if inspecting {
                                tr!("正在检查…", "正在檢查…", "Checking…").to_owned()
                            } else {
                                tr_format!("更新至 {}", "更新至 {}", "Update to {}", avail.version)
                            },
                            Kind::Primary,
                        )
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.begin_update(update_id.clone(), window, cx);
                        }))
                        .into_any_element(),
                    );
                } else if matches!(info.source, Some(PluginSource::Local { .. })) {
                    let reload_id = pid.clone();
                    buttons.push(
                        Button::new(
                            "detail-reload-local",
                            tr!(
                                "从本地目录重新安装",
                                "從本地目錄重新安裝",
                                "Reinstall from folder"
                            ),
                            Kind::Secondary,
                        )
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.begin_update(reload_id.clone(), window, cx);
                        }))
                        .into_any_element(),
                    );
                }

                if has_version {
                    let toggle_id = pid.clone();
                    let next_enabled = !info.enabled;
                    buttons.push(
                        Button::new(
                            "detail-toggle",
                            if info.enabled {
                                tr!("停用", "停用", "Disable")
                            } else {
                                tr!("启用", "啟用", "Enable")
                            },
                            Kind::Secondary,
                        )
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.toggle_enabled(toggle_id.clone(), next_enabled, window, cx);
                        }))
                        .into_any_element(),
                    );
                }

                if let Some(prev) = &info.previous {
                    let rollback_id = pid.clone();
                    buttons.push(
                        Button::new(
                            "detail-rollback",
                            tr_format!(
                                "换回上一版（{prev}）",
                                "換回上一版（{prev}）",
                                "Restore {prev}"
                            ),
                            Kind::Secondary,
                        )
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.detail_error = this
                                .tasks
                                .read(cx)
                                .service()
                                .rollback_plugin(&rollback_id)
                                .err()
                                .map(|error| crate::i18n::error(&error));
                            cx.notify();
                        }))
                        .into_any_element(),
                    );
                }

                if has_version {
                    let data_id = pid.clone();
                    buttons.push(
                        Button::new(
                            "detail-data-dir",
                            tr!("打开数据目录", "開啟資料目錄", "Open data folder"),
                            Kind::Secondary,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            match this.tasks.read(cx).service().plugin_data_dir(&data_id) {
                                Ok(dir) => {
                                    this.detail_error = None;
                                    cx.open_with_system(&dir);
                                }
                                Err(error) => {
                                    this.detail_error = Some(crate::i18n::error(&error));
                                }
                            }
                            cx.notify();
                        }))
                        .into_any_element(),
                    );
                }

                let confirming = self.confirm_uninstall.as_deref() == Some(id);
                let uninstall_id = pid.clone();
                buttons.push(
                    Button::new(
                        "detail-uninstall",
                        if confirming {
                            tr!(
                                "再次点击以卸载并删除数据",
                                "再次按一下以卸載並刪除資料",
                                "Click again to uninstall and delete data"
                            )
                        } else {
                            tr!("卸载", "卸載", "Uninstall")
                        },
                        if confirming { Kind::Warn } else { Kind::Text },
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.confirm_uninstall.as_deref() == Some(uninstall_id.as_str()) {
                            this.confirm_uninstall = None;
                            this.detail_error = this
                                .tasks
                                .read(cx)
                                .service()
                                .uninstall_plugin(&uninstall_id)
                                .err()
                                .map(|error| crate::i18n::error(&error));
                        } else {
                            this.confirm_uninstall = Some(uninstall_id.clone());
                        }
                        cx.notify();
                    }))
                    .into_any_element(),
                );
            }
        }

        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .children(buttons)
    }

    /// 渠道选择与自动更新开关（仅已装且来自仓库的插件显示）。
    fn render_channel_and_auto(
        &self,
        id: &str,
        info: &PluginInfo,
        listing: Option<&Listing>,
        cx: &Context<Self>,
    ) -> Div {
        let current_channel = match &info.source {
            Some(PluginSource::Repo { channel, .. }) => channel.as_str(),
            _ => "stable",
        };
        let multi_channels = listing.filter(|l| l.channels.len() > 1);
        let pid_auto = id.to_owned();

        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(28.))
            .gap_y(px(12.))
            .when_some(multi_channels, |row, listing| {
                let channels = listing.channels.keys().cloned().collect::<Vec<_>>();
                row.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(widgets::caption(tr!(
                            "更新渠道",
                            "更新渠道",
                            "Update channel"
                        )))
                        .child(div().flex().flex_wrap().gap(px(6.)).children(
                            channels.into_iter().map(|channel| {
                                let selected = channel == current_channel;
                                let pid = id.to_owned();
                                let label = text::channel_label(&channel);
                                let chip_id = format!("channel-{id}-{channel}");
                                widgets::chip(
                                    chip_id,
                                    label,
                                    selected,
                                    Toward::Right,
                                    cx.listener(move |this, _, _, cx| {
                                        this.detail_error = this
                                            .tasks
                                            .read(cx)
                                            .service()
                                            .set_plugin_channel(&pid, &channel)
                                            .err()
                                            .map(|error| crate::i18n::error(&error));
                                        cx.notify();
                                    }),
                                )
                            }),
                        )),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(widgets::caption(tr!(
                        "自动更新",
                        "自動更新",
                        "Automatic updates"
                    )))
                    .child(
                        div().flex().gap(px(6.)).children(
                            [
                                ("auto-on", tr!("开启", "開啟", "On"), true),
                                ("auto-off", tr!("关闭", "關閉", "Off"), false),
                            ]
                            .map(|(key, label, value)| {
                                let pid = pid_auto.clone();
                                widgets::chip(
                                    SharedString::from(format!("{key}-{id}")),
                                    label,
                                    info.auto_update == value,
                                    Toward::Right,
                                    cx.listener(move |this, _, _, cx| {
                                        this.detail_error = this
                                            .tasks
                                            .read(cx)
                                            .service()
                                            .set_plugin_auto_update(&pid, value)
                                            .err()
                                            .map(|error| crate::i18n::error(&error));
                                        cx.notify();
                                    }),
                                )
                            }),
                        ),
                    ),
            )
    }

    /// 通用设置项区（支持 `bool`、`enum`、`string`、`secret`、`choice` 五种类型）。
    fn render_settings_section(
        &self,
        id: &str,
        info: &PluginInfo,
        highlighted: bool,
        cx: &Context<Self>,
    ) -> Div {
        let mut container = div()
            .pt(px(16.))
            .border_t_1()
            .border_color(theme::rule())
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(widgets::caption(tr!("设置", "設定", "Settings")))
            .children(
                info.settings
                    .iter()
                    .map(|setting| self.render_setting_item(id, info, setting, cx)),
            );
        if highlighted {
            container = div()
                .p(px(16.))
                .rounded(px(widgets::CONTAINER_RADIUS))
                .bg(theme::alpha(theme::accent(), 0.05))
                .border_1()
                .border_color(theme::alpha(theme::accent(), 0.45))
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(widgets::caption(tr!("设置", "設定", "Settings")))
                .children(
                    info.settings
                        .iter()
                        .map(|setting| self.render_setting_item(id, info, setting, cx)),
                );
        }
        container
    }

    fn render_setting_item(
        &self,
        id: &str,
        info: &PluginInfo,
        setting: &SettingValue,
        cx: &Context<Self>,
    ) -> Div {
        let key = setting.def.key.clone();
        let pair = (id.to_owned(), key.clone());
        let error = self.settings_errors.get(&pair).cloned();

        let control: AnyElement = match &setting.def.kind {
            SettingKind::Bool { .. } => {
                let current = setting.value.as_bool().unwrap_or(false);
                div()
                    .flex()
                    .gap(px(8.))
                    .children(
                        [
                            (tr!("开启", "開啟", "On"), true),
                            (tr!("关闭", "關閉", "Off"), false),
                        ]
                        .map(|(label, val)| {
                            let pid = id.to_owned();
                            let skey = key.clone();
                            widgets::chip(
                                format!("set-bool-{id}-{key}-{val}"),
                                label,
                                current == val,
                                Toward::Right,
                                cx.listener(move |this, _, _, cx| {
                                    this.save_setting_value(
                                        &pid,
                                        &skey,
                                        serde_json::Value::Bool(val),
                                        cx,
                                    );
                                }),
                            )
                        }),
                    )
                    .into_any_element()
            }
            SettingKind::Enum { options, .. } => {
                let current = setting.value.as_str().unwrap_or_default();
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .children(options.iter().enumerate().map(|(idx, opt)| {
                        let pid = id.to_owned();
                        let skey = key.clone();
                        let val = opt.value.clone();
                        widgets::chip(
                            format!("set-enum-{id}-{key}-{idx}"),
                            crate::i18n::plugin(&opt.label, &opt.label_i18n).to_owned(),
                            current == opt.value,
                            Toward::Right,
                            cx.listener(move |this, _, _, cx| {
                                this.save_setting_value(
                                    &pid,
                                    &skey,
                                    serde_json::Value::String(val.clone()),
                                    cx,
                                );
                            }),
                        )
                    }))
                    .into_any_element()
            }
            SettingKind::String { .. } => {
                let pid = id.to_owned();
                let skey = key.clone();
                if let Some(input) = self.settings_inputs.get(&pair) {
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            widgets::input_frame()
                                .flex_1()
                                .min_w(px(200.))
                                .max_w(px(360.))
                                .px(px(8.))
                                .child(Input::new(input).appearance(false)),
                        )
                        .child(
                            Button::new(
                                format!("set-str-save-{id}-{key}"),
                                tr!("保存", "儲存", "Save"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.save_string_setting(&pid, &skey, cx);
                                },
                            )),
                        )
                        .into_any_element()
                } else {
                    div().into_any_element()
                }
            }
            SettingKind::Secret => {
                let has_value = setting.value.as_bool().unwrap_or(false);
                let pid_save = id.to_owned();
                let skey_save = key.clone();
                let pid_clear = id.to_owned();
                let skey_clear = key.clone();
                if let Some(input) = self.settings_inputs.get(&pair) {
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            widgets::input_frame()
                                .flex_1()
                                .min_w(px(200.))
                                .max_w(px(360.))
                                .px(px(8.))
                                .child(Input::new(input).appearance(false)),
                        )
                        .child(
                            Button::new(
                                format!("set-secret-save-{id}-{key}"),
                                tr!("保存", "儲存", "Save"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.save_secret_setting(&pid_save, &skey_save, window, cx);
                                },
                            )),
                        )
                        .when(has_value, |row| {
                            row.child(
                                Button::new(
                                    format!("set-secret-clear-{id}-{key}"),
                                    tr!("清除", "清除", "Clear"),
                                    Kind::Text,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.save_setting_value(
                                            &pid_clear,
                                            &skey_clear,
                                            serde_json::Value::String(String::new()),
                                            cx,
                                        );
                                    },
                                )),
                            )
                        })
                        .into_any_element()
                } else {
                    div().into_any_element()
                }
            }
            SettingKind::Choice { .. } => {
                self.render_choice_setting(id, info, &key, setting.value.as_str().unwrap_or(""), cx)
            }
        };

        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::ink())
                    .child(
                        crate::i18n::plugin(&setting.def.title, &setting.def.title_i18n).to_owned(),
                    ),
            )
            .child(control)
            .when_some(error, |col, msg| col.child(widgets::error_text(msg)))
    }

    /// 渲染动态 `choice` 设置项：由插件的 `options` 操作实时提供候选项。
    fn render_choice_setting(
        &self,
        id: &str,
        info: &PluginInfo,
        key: &str,
        current: &str,
        cx: &Context<Self>,
    ) -> AnyElement {
        if !info.enabled {
            return widgets::note(
                tr!(
                    "启用插件后可读取可选项",
                    "啟用外掛後可讀取可選項",
                    "Enable this plugin to load options"
                ),
                false,
            )
            .into_any_element();
        }
        if !matches!(
            info.state,
            PluginState::Ready | PluginState::UpdateFailed(_)
        ) {
            return widgets::note(
                tr!(
                    "插件就绪后可读取可选项",
                    "外掛就緒後可讀取可選項",
                    "Options will be available when the plugin is ready"
                ),
                false,
            )
            .into_any_element();
        }
        let pair = (id.to_owned(), key.to_owned());
        let refresh_id = id.to_owned();
        let refresh_btn = Button::new(
            format!("choice-refresh-{id}-{key}"),
            tr!("刷新选项", "重新整理選項", "Refresh options"),
            Kind::Text,
        )
        .size(Size::Small)
        .on_click(cx.listener(move |this, _, _, cx| {
            this.ensure_choices_for(&refresh_id, true, cx);
        }));

        match self.choice_options.get(&pair) {
            None | Some(ChoiceState::Loading) => widgets::note(
                tr!("正在读取可选项…", "正在讀取可選項…", "Loading options…"),
                false,
            )
            .into_any_element(),
            Some(ChoiceState::Failed(reason)) => div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(6.))
                .child(widgets::error_text(tr_format!(
                    "无法读取可选项：{reason}",
                    "無法讀取可選項：{reason}",
                    "Could not load options. {reason}"
                )))
                .child(refresh_btn)
                .into_any_element(),
            Some(ChoiceState::Ready(options)) if options.is_empty() => div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(widgets::note(
                    tr!("暂无可选项", "暫無可選項", "No options available"),
                    false,
                ))
                .child(refresh_btn)
                .into_any_element(),
            Some(ChoiceState::Ready(options)) => {
                let mut disabled_notes: Vec<String> = Vec::new();
                let chips: Vec<AnyElement> = options
                    .iter()
                    .enumerate()
                    .map(|(idx, opt)| {
                        if opt.enabled {
                            let pid = id.to_owned();
                            let skey = key.to_owned();
                            let val = opt.value.clone();
                            widgets::chip(
                                format!("choice-{id}-{key}-{idx}"),
                                crate::i18n::plugin(&opt.label, &opt.label_i18n).to_owned(),
                                current == opt.value,
                                Toward::Right,
                                cx.listener(move |this, _, _, cx| {
                                    this.save_setting_value(
                                        &pid,
                                        &skey,
                                        serde_json::Value::String(val.clone()),
                                        cx,
                                    );
                                }),
                            )
                            .into_any_element()
                        } else {
                            if let Some(reason) = opt
                                .reason_i18n
                                .get(crate::i18n::current().tag())
                                .or(opt.reason.as_deref())
                            {
                                disabled_notes.push(tr_format!(
                                    "{}：{reason}",
                                    "{}：{reason}",
                                    "{} · {reason}",
                                    crate::i18n::plugin(&opt.label, &opt.label_i18n)
                                ));
                            }
                            div()
                                .h(px(30.))
                                .px(px(12.))
                                .flex()
                                .items_center()
                                .rounded(px(CONTROL_RADIUS))
                                .border_1()
                                .border_color(theme::rule())
                                .text_size(px(12.5))
                                .text_color(theme::ink_3())
                                .opacity(0.6)
                                .child(crate::i18n::plugin(&opt.label, &opt.label_i18n).to_owned())
                                .into_any_element()
                        }
                    })
                    .collect();

                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .children(chips)
                            .child(refresh_btn),
                    )
                    .when(!disabled_notes.is_empty(), |col| {
                        col.child(widgets::caption(disabled_notes.join(tr!("；", "；", ". "))))
                    })
                    .into_any_element()
            }
        }
    }

    /// 「支持的网站」一节：重合主机用警告色置顶并支持按主机切换首选插件，其余主机紧凑展示并支持展开。
    fn render_hosts_section(
        &self,
        id: &str,
        installed: Option<&PluginInfo>,
        listing: Option<&Listing>,
        active_release: Option<&Release>,
        cx: &Context<Self>,
    ) -> Div {
        let (hosts, any_host): (Vec<HostPattern>, bool) = if let Some(info) = installed
            && (!info.hosts.is_empty() || info.any_host)
        {
            (text::visible_hosts(&info.hosts), info.any_host)
        } else if let Some(release) = active_release {
            text::claims_hosts(&release.claims)
        } else if let Some(listing) = listing {
            text::listing_hosts(listing)
        } else {
            (Vec::new(), false)
        };

        let overlaps: Vec<&SiteChoice> = self
            .sites
            .iter()
            .filter(|site| {
                !text::is_internal_host(&site.host)
                    && site.plugins.iter().any(|plugin| plugin == id)
            })
            .collect();
        let has_overlaps = !overlaps.is_empty();
        let overlap_set: BTreeSet<&str> = overlaps.iter().map(|s| s.host.as_str()).collect();
        let normal_hosts: Vec<String> = hosts
            .into_iter()
            .map(|pat| pat.as_pattern_str())
            .filter(|host| !overlap_set.contains(host.as_str()))
            .collect();

        let total_normal = normal_hosts.len();
        let shown_count = if self.expanded_hosts {
            total_normal
        } else {
            total_normal.min(HOSTS_COLLAPSED)
        };

        div()
            .pt(px(16.))
            .border_t_1()
            .border_color(theme::rule())
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(widgets::caption(tr_format!(
                "支持的网站{}",
                "支援的網站{}",
                "Supported sites{}",
                if total_normal + overlaps.len() > 0 {
                    tr_format!(
                        "（{} 个）",
                        "（{} 個）",
                        " ({})",
                        total_normal + overlaps.len()
                    )
                } else {
                    String::new()
                }
            )))
            .when(!overlaps.is_empty(), |sec| {
                sec.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(widgets::note(
                            tr!(
                                "以下网站同时由多个已启用插件支持，可按网站指定默认使用的插件：",
                                "以下網站同時由多個已啟用外掛支援，可按網站指定預設使用的外掛：",
                                "Multiple plugins support these sites. Choose a default for each."
                            ),
                            true,
                        ))
                        .children(overlaps.into_iter().map(|site| {
                            let host = site.host.clone();
                            div()
                                .px(px(12.))
                                .py(px(8.))
                                .rounded(px(CONTROL_RADIUS))
                                .bg(theme::alpha(theme::warn(), 0.08))
                                .border_1()
                                .border_color(theme::alpha(theme::warn(), 0.35))
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap(px(10.))
                                .child(
                                    widgets::mono(div())
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::warn())
                                        .child(host.clone()),
                                )
                                .child(div().flex().flex_wrap().gap(px(6.)).children(
                                    site.plugins.iter().map(|candidate| {
                                        let host_key = host.clone();
                                        let picked = candidate.clone();
                                        let label = self.plugin_name(candidate);
                                        widgets::chip(
                                            format!("site-{host}-{candidate}"),
                                            label,
                                            site.chosen == *candidate,
                                            Toward::Right,
                                            cx.listener(move |this, _, _, cx| {
                                                this.detail_error = this
                                                    .tasks
                                                    .read(cx)
                                                    .service()
                                                    .set_site_plugin(&host_key, &picked)
                                                    .err()
                                                    .map(|error| crate::i18n::error(&error));
                                                cx.notify();
                                            }),
                                        )
                                        .h(px(26.))
                                        .px(px(10.))
                                        .text_size(px(12.))
                                    }),
                                ))
                        })),
                )
            })
            .when(total_normal > 0, |sec| {
                sec.child(div().flex().flex_wrap().gap(px(6.)).children(
                    normal_hosts.into_iter().take(shown_count).map(|host| {
                        widgets::mono(div())
                            .px(px(8.))
                            .py(px(3.))
                            .rounded(px(widgets::KEY_RADIUS))
                            .bg(theme::wash())
                            .border_1()
                            .border_color(theme::rule())
                            .text_size(px(11.5))
                            .text_color(theme::ink_2())
                            .child(host)
                    }),
                ))
            })
            .when(total_normal > HOSTS_COLLAPSED, |sec| {
                let expanded = self.expanded_hosts;
                sec.child(
                    div().flex().child(
                        Button::new(
                            "toggle-hosts",
                            if expanded {
                                tr!("收起网站列表", "收起網站清單", "Show fewer sites").to_owned()
                            } else {
                                tr_format!(
                                    "展开全部 {total_normal} 个网站",
                                    "展開全部 {total_normal} 個網站",
                                    "Show all {total_normal} sites"
                                )
                            },
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.expanded_hosts = !this.expanded_hosts;
                            cx.notify();
                        })),
                    ),
                )
            })
            .when(any_host, |sec| {
                sec.child(widgets::caption(tr!(
                    "另包含按正则匹配任意主机的规则。",
                    "另包含按正則匹配任意主機的規則。",
                    "Also matches URL patterns on any host."
                )))
            })
            .when(total_normal == 0 && !any_host && !has_overlaps, |sec| {
                sec.child(widgets::caption(tr!(
                    "未声明特定网站",
                    "未聲明特定網站",
                    "No specific sites listed"
                )))
            })
    }

    /// 「说明」一节：仓库按提交拉取的 README（只渲染标题、段落、列表、代码，不加载图片与 HTML）。
    fn render_readme_section(&self, sel: &SelectedPlugin, cx: &Context<Self>) -> Div {
        let body: AnyElement = match &self.readme {
            Some((cached_sel, _, state)) if cached_sel.same(sel) => match state {
                ReadmeState::Loading => widgets::note(
                    tr!("正在加载说明…", "正在載入說明…", "Loading documentation…"),
                    false,
                )
                .into_any_element(),
                ReadmeState::Ready(Some(text)) => readme::render(text).into_any_element(),
                ReadmeState::Ready(None) => widgets::caption(tr!(
                    "该插件未提供说明文档",
                    "該外掛未提供說明文件",
                    "This plugin has no documentation"
                ))
                .into_any_element(),
                ReadmeState::Failed(reason) => {
                    let retry_sel = sel.clone();
                    div()
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap(px(8.))
                        .child(widgets::error_text(tr_format!(
                            "无法加载说明文档：{reason}",
                            "無法載入說明文件：{reason}",
                            "Could not load documentation. {reason}"
                        )))
                        .child(
                            Button::new(
                                "readme-retry",
                                tr!("重试", "重試", "Retry"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.ensure_readme(&retry_sel, true, cx);
                                },
                            )),
                        )
                        .into_any_element()
                }
            },
            _ => widgets::note(
                tr!("正在加载说明…", "正在載入說明…", "Loading documentation…"),
                false,
            )
            .into_any_element(),
        };

        div()
            .pt(px(16.))
            .border_t_1()
            .border_color(theme::rule())
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(widgets::caption(tr!("说明", "說明", "Documentation")))
            .child(body)
    }

    /// 详情右栏交互视图（稿 `L2` 登录 / 稿 `L3` 浏览）。
    fn render_detail_flow(
        &self,
        active: &ActiveDetailFlow,
        single: bool,
        cx: &Context<Self>,
    ) -> Div {
        let now = std::time::Instant::now();
        let snap = &active.snapshot;
        let compact_list = active.compact_list(single);
        let title_text = match &snap.phase {
            PluginFlowPhase::Showing { view, .. } if !compact_list => {
                crate::i18n::plugin(&view.title, &view.title_i18n).to_owned()
            }
            _ => active.fallback_title.clone(),
        };
        let status_pill = plugin_ui::flow_status_pill(snap, active.kind, now);
        let pad_x = if single { SIDE } else { COLUMN_GAP };

        let top_bar = div()
            .flex_none()
            .px(px(pad_x))
            .pt(px(if active.browser().is_some() { 10. } else { 20. }))
            .pb(px(10.))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .when(!compact_list, |row| row.children(active.current_avatar()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::ink())
                    .child(title_text),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .when_some(status_pill, |right, pill| {
                        right.child(
                            div()
                                .max_w(px(160.))
                                .truncate()
                                .px(px(9.))
                                .py(px(3.))
                                .rounded(px(7.))
                                .border_1()
                                .border_color(theme::rule())
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .child(pill),
                        )
                    })
                    .child(
                        Button::new(
                            "close-plugins-flow",
                            tr!("返回详情", "返回詳情", "Back to details"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.cancel_active_flow(window, cx);
                        })),
                    )
                    .when(!single || !active.navigation.show_content, |row| {
                        row.child(widgets::kbd("Esc"))
                    }),
            );

        let source_bar =
            div()
                .flex_none()
                .px(px(pad_x))
                .pb(px(14.))
                .child(plugin_ui::render_host_source_line(
                    &snap.plugin_name,
                    &snap.plugin_name_i18n,
                    snap.plugin_version.as_deref(),
                    snap.plugin_source.as_ref(),
                    snap.plugin_commit.as_deref(),
                    active.kind == FlowKind::Login,
                ));

        let can_login = self
            .installed
            .iter()
            .any(|p| p.id == active.plugin_id && p.ops.contains(&Op::Login));
        let on_sign_in = (active.kind == FlowKind::Browse && can_login).then(|| {
            let pid = active.plugin_id.clone();
            let cb: plugin_ui::FlowControlFn<Self> =
                std::rc::Rc::new(move |this: &mut Self, window, cx| {
                    this.cancel_active_flow(window, cx);
                    this.start_login_flow(pid.clone(), window, cx);
                });
            cb
        });
        let (body, actions_row) = plugin_ui::render_flow_body_and_actions(
            snap,
            active.inputs.as_ref(),
            now,
            false,
            None,
            FlowCallbacks {
                media: Some(plugin_ui::MediaCallbacks {
                    current: |this: &mut Self| {
                        let active = this.active_flow.as_mut()?;
                        Some((&active.snapshot, active.inputs.as_mut()?))
                    },
                    more: |this, flow_id, rev, key, progress, cx| {
                        this.tasks
                            .read(cx)
                            .service()
                            .extend_plugin_media(flow_id, rev, key, progress);
                    },
                }),
                toward: Toward::Right,
                on_select_value: std::rc::Rc::new(|this: &mut Self, key, val, cx| {
                    this.select_flow_value(key, val, cx);
                }),
                on_submit_action: std::rc::Rc::new(|this: &mut Self, act_id, window, cx| {
                    this.submit_active_flow(act_id, window, cx);
                }),
                on_cancel: std::rc::Rc::new(|this: &mut Self, window, cx| {
                    this.cancel_active_flow(window, cx);
                }),
                on_reopen: std::rc::Rc::new(|this: &mut Self, window, cx| {
                    this.reopen_active_flow(window, cx);
                }),
                on_sign_in,
            },
            cx,
        );

        let page = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .bg(theme::alpha(theme::bg(), 0.78))
            .flex()
            .flex_col()
            .child(top_bar)
            .child(source_bar)
            .child(div().flex_none().mx(px(pad_x)).h(px(1.)).bg(theme::rule()));
        let page = if let PluginFlowPhase::Showing {
            view,
            group_error,
            navigation_error,
            media_error,
            avatar_error,
            busy_action,
            ..
        } = &snap.phase
            && [group_error, navigation_error, media_error, avatar_error]
                .iter()
                .any(|e| e.is_some())
        {
            let mut errors = Vec::new();
            for error in [group_error, navigation_error, media_error]
                .into_iter()
                .flatten()
            {
                errors.push(tr_format!(
                    "列表未完整加载。{error}",
                    "清單未完整載入。{error}",
                    "Could not load the full list. {error}"
                ));
            }
            if let Some(error) = avatar_error {
                errors.push(tr_format!(
                    "头像加载失败。{error}",
                    "頭像載入失敗。{error}",
                    "Could not load avatars. {error}"
                ));
            }
            let flow_id = snap.flow_id.clone();
            let rev = view.rev;
            page.child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .px(px(pad_x))
                    .py(px(6.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .max_h(px(72.))
                            .child(widgets::error_text(errors.join(" ")))
                            .overflow_y_scrollbar()
                            .id("flow-navigation-error"),
                    )
                    .child(
                        Button::new(
                            "flow-retry-navigation",
                            tr!("重试", "重試", "Retry"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .disabled(busy_action.is_some())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let Some(active) = this.active_flow.as_mut() else {
                                return;
                            };
                            if active.snapshot.flow_id == flow_id
                                && let PluginFlowPhase::Showing {
                                    view,
                                    busy_action: None,
                                    inline_error,
                                    ..
                                } = &mut active.snapshot.phase
                                && view.rev == rev
                                && let Err(err) = this
                                    .tasks
                                    .read(cx)
                                    .service()
                                    .retry_plugin_navigation(&flow_id, rev)
                            {
                                *inline_error = Some(crate::i18n::error(&err));
                                cx.notify();
                            }
                        })),
                    ),
            )
        } else {
            page
        };
        if let Some(view) = active.browser() {
            let page = if let PluginFlowPhase::Showing {
                inline_error: Some(err),
                ..
            } = &snap.phase
            {
                page.child(
                    div()
                        .max_h(px(90.))
                        .px(px(pad_x))
                        .py(px(6.))
                        .child(widgets::error_text(err.clone()))
                        .overflow_y_scrollbar()
                        .id("flow-notice-error"),
                )
            } else {
                page
            };
            return page.child(active.render_browser(view, single, body, actions_row, cx));
        }
        let panel = div()
            .flex_1()
            .min_h_0()
            .px(px(pad_x))
            .py(px(22.))
            .child(body);
        let continuous = matches!(&snap.phase, PluginFlowPhase::Showing { view, .. }
            if super::navigation::continuous(view));
        let page = if continuous {
            page.child(panel.flex().flex_col())
        } else {
            page.child(panel.overflow_y_scrollbar().id(SharedString::from(format!(
                "detail-flow-scroll-{}-{}",
                snap.flow_id,
                active.inputs.as_ref().map_or(0, |inputs| inputs.rev)
            ))))
        };
        page.child(
            div()
                .flex_none()
                .bg(theme::alpha(theme::bg(), 0.94))
                .flex()
                .flex_col()
                .child(div().mx(px(pad_x)).h(px(1.)).bg(theme::rule()))
                .child(
                    div()
                        .px(px(pad_x))
                        .pt(px(12.))
                        .pb(px(20.))
                        .child(actions_row),
                ),
        )
    }

    /// 详情页「账号」与「位置 / 浏览」一节（稿 `L1`：协议 3 声明 `provides` 的位置插件提供「在位置中打开 →」直达跳转；未声明 `provides` 的协议 2 插件保留原 `UiView` 浏览入口）。
    fn render_accounts_and_browse_section(
        &self,
        id: &str,
        info: &PluginInfo,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let has_login = info.ops.contains(&Op::Login);
        let has_provides = info.provides.is_some();
        let contributes_places = info
            .provides
            .as_ref()
            .is_some_and(|p| p.contributes_places());
        let has_legacy_browse =
            !has_provides && info.ops.contains(&Op::Browse) && !info.ui_entries.is_empty();
        if !has_login && !contributes_places && !has_legacy_browse {
            return None;
        }
        let usable = info.enabled
            && matches!(
                info.state,
                PluginState::Ready | PluginState::UpdateFailed(_)
            );
        if !usable {
            let reason = if !info.enabled {
                if contributes_places {
                    tr!(
                        "启用插件后可在「浏览」中打开与管理账号",
                        "啟用外掛後可在「瀏覽」中開啟與管理帳號",
                        "Enable this plugin to sign in or open in Browse"
                    )
                } else {
                    tr!(
                        "启用插件后可登录账号与浏览内容",
                        "啟用外掛後可登入帳號與瀏覽內容",
                        "Enable this plugin to sign in or browse"
                    )
                }
            } else if contributes_places {
                tr!(
                    "插件就绪后可在「浏览」中打开与管理账号",
                    "外掛就緒後可在「瀏覽」中開啟與管理帳號",
                    "Accounts and Browse access are available when the plugin is ready"
                )
            } else {
                tr!(
                    "插件就绪后可登录账号与浏览内容",
                    "外掛就緒後可登入帳號與瀏覽內容",
                    "Accounts and browse entries are available when the plugin is ready"
                )
            };
            return Some(widgets::note(reason, false));
        }

        let mut columns: Vec<AnyElement> = Vec::new();
        if has_login {
            let has_active_single_flight = self
                .tasks
                .read(cx)
                .service()
                .active_plugin_login(id)
                .is_some();
            let notice = self
                .detail_notice
                .as_ref()
                .filter(|(pid, _)| pid == id)
                .map(|(_, msg)| msg.clone());
            let total_accounts = info.accounts.len();
            let mut acct_children: Vec<AnyElement> = Vec::new();
            acct_children
                .push(widgets::caption(tr!("账号", "帳號", "Accounts")).into_any_element());
            if let Some(msg) = notice {
                acct_children.push(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::accent())
                        .child(msg)
                        .into_any_element(),
                );
            }
            if info.accounts.is_empty() {
                let pid = id.to_owned();
                let btn_label = if has_active_single_flight {
                    tr!("继续登录…", "繼續登入…", "Continue sign-in…")
                } else {
                    tr!("登录", "登入", "Sign in")
                };
                acct_children.push(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(12.))
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(theme::ink_2())
                                .child(tr!("尚未登录账号", "尚未登入帳號", "No account signed in")),
                        )
                        .child(
                            Button::new(
                                SharedString::from(format!("plugin-login-{id}")),
                                btn_label,
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.start_login_flow(pid.clone(), window, cx);
                                },
                            )),
                        )
                        .into_any_element(),
                );
            } else {
                for (a_idx, acc) in info.accounts.iter().enumerate() {
                    acct_children.push(
                        self.render_account_card(id, acc, a_idx, total_accounts, cx)
                            .into_any_element(),
                    );
                }
                let pid = id.to_owned();
                let add_label = if has_active_single_flight {
                    tr!(
                        "继续进行中的登录…",
                        "繼續進行中的登入…",
                        "Continue active sign-in…"
                    )
                } else {
                    tr!("登录其他账号", "登入其他帳號", "Sign in to another account")
                };
                acct_children.push(
                    div()
                        .flex()
                        .child(
                            Button::new(
                                SharedString::from(format!("plugin-login-more-{id}")),
                                add_label,
                                Kind::Text,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.start_login_flow(pid.clone(), window, cx);
                                },
                            )),
                        )
                        .into_any_element(),
                );
            }

            columns.push(
                div()
                    .flex_1()
                    .min_w(px(260.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .children(acct_children)
                    .into_any_element(),
            );
        }

        if contributes_places {
            let anon_usable = info.provides.as_ref().is_some_and(|p| {
                p.storage.as_ref().is_some_and(|s| !s.accounts)
                    || p.generic.as_ref().is_some_and(|g| {
                        g.search.is_some() || g.lists.iter().any(|l| !l.requires_account)
                    })
            });
            let has_account_lists = info.provides.as_ref().is_some_and(|p| {
                p.generic
                    .as_ref()
                    .is_some_and(|g| g.lists.iter().any(|l| l.requires_account))
            });
            let active_account = PluginAccountInfo::for_browse(&info.accounts).or_else(|| {
                info.accounts
                    .iter()
                    .find(|acc| acc.state == PluginAccountState::Active)
            });
            let signing_out = active_account.is_some_and(|acc| {
                self.tasks
                    .read(cx)
                    .service()
                    .plugin_account_signing_out(id, &acc.account_id)
            });
            let mut heading = tr!("浏览", "瀏覽", "Browse").to_owned();
            if let Some(account) = active_account.filter(|_| info.accounts.len() > 1) {
                heading.push_str(" · ");
                heading.push_str(account.handle.as_deref().unwrap_or(&account.account_id));
            }
            let pid = id.to_owned();
            let target_account_id = active_account.map(|acc| acc.account_id.clone());
            let btn_kind = if info.update.is_none() && !signing_out {
                Kind::Primary
            } else {
                Kind::Secondary
            };
            let helper_hint = if active_account.is_none() {
                let text = if !info.accounts.is_empty() {
                    Some(tr!(
                        "账号已过期，进入后可原地重新登录",
                        "帳號已過期，進入後可原地重新登入",
                        "Account expired. You can sign in again directly in Browse"
                    ))
                } else if anon_usable && has_account_lists {
                    Some(tr!(
                        "公开内容免登录可直接搜索与下载；登录账号后可同步个人列表",
                        "公開內容免登入可直接搜尋與下載；登入帳號後可同步個人清單",
                        "Browse public content without signing in. Sign in to sync personal lists"
                    ))
                } else if !anon_usable {
                    Some(tr!(
                        "进入后可直接连接服务器或登录账号",
                        "進入後可直接連接伺服器或登入帳號",
                        "Open to connect your server or sign in directly"
                    ))
                } else {
                    None
                };
                text.map(|t| {
                    div()
                        .text_size(px(12.))
                        .line_height(px(17.5))
                        .text_color(theme::ink_3())
                        .child(t)
                })
            } else {
                None
            };

            columns.push(
                div()
                    .flex_1()
                    .min_w(px(200.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(widgets::caption(heading).truncate())
                    .child(
                        div().flex().flex_wrap().items_center().gap(px(8.)).child(
                            Button::new(
                                SharedString::from(format!("plugin-open-places-{id}")),
                                tr!("在浏览中打开 →", "在瀏覽中開啟 →", "Open in Browse →"),
                                btn_kind,
                            )
                            .disabled(signing_out)
                            .on_click(cx.listener(
                                move |_, _, _, cx| {
                                    cx.emit(PluginsEvent::OpenInPlaces {
                                        plugin_id: pid.clone(),
                                        account_id: target_account_id.clone(),
                                    });
                                },
                            )),
                        ),
                    )
                    .children(helper_hint)
                    .into_any_element(),
            );
        } else if has_legacy_browse {
            let browse_account = PluginAccountInfo::for_browse(&info.accounts);
            let signing_out = browse_account.is_some_and(|acc| {
                self.tasks
                    .read(cx)
                    .service()
                    .plugin_account_signing_out(id, &acc.account_id)
            });
            let mut heading = tr!("浏览", "瀏覽", "Browse").to_owned();
            if let Some(account) = browse_account.filter(|_| info.accounts.len() > 1) {
                heading.push_str(" · ");
                heading.push_str(account.handle.as_deref().unwrap_or(&account.account_id));
            }
            let any_requires_account = info.ui_entries.iter().any(|e| e.requires_account);
            let entry_buttons: Vec<AnyElement> = info
                .ui_entries
                .iter()
                .map(|entry| {
                    let pid = id.to_owned();
                    let ekey = entry.key.clone();
                    let label = crate::i18n::plugin(&entry.label, &entry.label_i18n).to_owned();
                    let fallback = label.clone();
                    let blocked =
                        signing_out || (entry.requires_account && browse_account.is_none());
                    Button::new(
                        SharedString::from(format!("plugin-browse-{id}-{}", entry.key)),
                        label,
                        Kind::Secondary,
                    )
                    .disabled(blocked)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.start_browse_flow(
                            pid.clone(),
                            ekey.clone(),
                            fallback.clone(),
                            window,
                            cx,
                        );
                    }))
                    .into_any_element()
                })
                .collect();

            let blocked_hint = (any_requires_account && browse_account.is_none()).then(|| {
                let text = if info.accounts.is_empty() {
                    tr!("登录账号后可用", "登入帳號後可用", "Sign in to use")
                } else if info.accounts.iter().any(|a| a.state == PluginAccountState::Active) {
                    tr!(
                        "默认账号已过期。请重新登录，或将其他账号设为默认。",
                        "預設帳號已過期。請重新登入，或將其他帳號設為預設。",
                        "Your default account has expired. Sign in again or set another account as default."
                    )
                } else {
                    tr!(
                        "重新登录账号后可用",
                        "重新登入帳號後可用",
                        "Sign in again to use"
                    )
                };
                div()
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .child(text)
            });

            columns.push(
                div()
                    .flex_1()
                    .min_w(px(200.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(widgets::caption(heading).truncate())
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .children(entry_buttons),
                    )
                    .children(blocked_hint)
                    .into_any_element(),
            );
        }

        Some(
            div()
                .pt(px(14.))
                .border_t_1()
                .border_color(theme::rule())
                .flex()
                .flex_wrap()
                .items_start()
                .gap_x(px(28.))
                .gap_y(px(16.))
                .children(columns),
        )
    }

    fn render_account_card(
        &self,
        plugin_id: &str,
        acc: &PluginAccountInfo,
        idx: usize,
        total_accounts: usize,
        cx: &Context<Self>,
    ) -> Div {
        let avatar_char = acc
            .name
            .chars()
            .next()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "•".to_owned());
        let handle_or_id = acc.handle.as_deref().unwrap_or(&acc.account_id).to_owned();
        let day = crate::clock::local(acc.logged_in_at, "%m-%d").unwrap_or_else(|| "—".to_owned());
        let is_expired = acc.state == PluginAccountState::Expired;
        let signing_out = self
            .tasks
            .read(cx)
            .service()
            .plugin_account_signing_out(plugin_id, &acc.account_id);

        let mut meta_parts: Vec<String> = Vec::new();
        if total_accounts >= 2 && acc.is_default {
            meta_parts.push(tr!("默认", "預設", "Default").to_owned());
        }
        meta_parts.push(if signing_out {
            tr!("正在退出…", "正在登出…", "Signing out…").to_owned()
        } else if is_expired {
            tr_format!("已过期 · {day}", "已過期 · {day}", "Expired · {day}")
        } else {
            tr_format!("已登录 · {day}", "已登入 · {day}", "Signed in · {day}")
        });
        if let Some(det) = acc.detail.as_deref() {
            let localized = crate::i18n::plugin(det, &acc.detail_i18n);
            if !localized.is_empty() {
                meta_parts.push(localized.to_owned());
            }
        }

        let confirming_count = self
            .confirm_logout
            .as_ref()
            .filter(|(pid, aid, _)| !signing_out && pid == plugin_id && aid == &acc.account_id)
            .map(|(_, _, n)| *n);

        let pid_def = plugin_id.to_owned();
        let aid_def = acc.account_id.clone();
        let pid_out = plugin_id.to_owned();
        let aid_out = acc.account_id.clone();

        div()
            .px(px(14.))
            .py(px(12.))
            .rounded(px(widgets::CONTAINER_RADIUS))
            .bg(theme::wash())
            .border_1()
            .border_color(if is_expired {
                theme::alpha(theme::warn(), 0.45)
            } else {
                theme::rule()
            })
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .w(px(34.))
                            .h(px(34.))
                            .rounded_full()
                            .flex_none()
                            .bg(theme::wash())
                            .border_1()
                            .border_color(theme::outline())
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(14.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink())
                            .child(avatar_char),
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
                                    .flex()
                                    .items_baseline()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme::ink())
                                            .child(acc.name.clone()),
                                    )
                                    .child(
                                        widgets::mono(div())
                                            .flex_none()
                                            .text_size(px(11.5))
                                            .text_color(theme::ink_3())
                                            .child(handle_or_id),
                                    ),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.))
                                    .text_color(if is_expired {
                                        theme::warn()
                                    } else {
                                        theme::ink_3()
                                    })
                                    .child(meta_parts.join(" · ")),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .when(!signing_out && total_accounts >= 2 && !acc.is_default, |ops| {
                                ops.child(
                                    Button::new(
                                        SharedString::from(format!("acct-default-{plugin_id}-{idx}")),
                                        tr!("设为默认", "設為預設", "Set default"),
                                        Kind::Text,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.detail_error = this
                                            .tasks
                                            .read(cx)
                                            .service()
                                            .set_default_plugin_account(&pid_def, &aid_def)
                                            .err()
                                            .map(|err| crate::i18n::error(&err));
                                        cx.notify();
                                    })),
                                )
                            })
                            .when(!signing_out && is_expired, |ops| {
                                let pid_re = plugin_id.to_owned();
                                ops.child(
                                    Button::new(
                                        SharedString::from(format!("acct-relogin-{plugin_id}-{idx}")),
                                        tr!("重新登录", "重新登入", "Sign in again"),
                                        Kind::Warn,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.start_login_flow(pid_re.clone(), window, cx);
                                    })),
                                )
                            })
                            .child(
                                Button::new(
                                    SharedString::from(format!("acct-logout-{plugin_id}-{idx}")),
                                    tr!("退出登录", "登出", "Sign out"),
                                    Kind::Text,
                                )
                                .size(Size::Small)
                                .disabled(signing_out)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.request_logout_account(
                                        pid_out.clone(),
                                        aid_out.clone(),
                                        cx,
                                    );
                                })),
                            ),
                    ),
            )
            .when_some(confirming_count, |card, active_tasks| {
                let pid_yes = plugin_id.to_owned();
                let aid_yes = acc.account_id.clone();
                card.child(
                    div()
                        .pt(px(8.))
                        .border_t_1()
                        .border_color(theme::rule())
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(180.))
                                .text_size(px(12.))
                                .line_height(px(18.))
                                .text_color(theme::warn())
                                .child(tr_format!(
                                    "将停止正在使用此账号的 {active_tasks} 个任务并清除本地会话数据。",
                                    "將停止正在使用此帳號的 {active_tasks} 個任務並清除本機工作階段資料。",
                                    "Stops {active_tasks} active tasks using this account and clears local session data."
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    Button::new(
                                        SharedString::from(format!(
                                            "acct-logout-cancel-{plugin_id}-{idx}"
                                        )),
                                        tr!("取消", "取消", "Cancel"),
                                        Kind::Text,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_logout = None;
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    Button::new(
                                        SharedString::from(format!(
                                            "acct-logout-confirm-{plugin_id}-{idx}"
                                        )),
                                        tr!("确认退出", "確認登出", "Sign out"),
                                        Kind::Warn,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.execute_logout_account(
                                            pid_yes.clone(),
                                            aid_yes.clone(),
                                            cx,
                                        );
                                    })),
                                ),
                        ),
                )
            })
    }
}

/// 「版本记录」一节。
fn render_history_section(listing: &Listing) -> Div {
    div()
        .pt(px(16.))
        .border_t_1()
        .border_color(theme::rule())
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(widgets::caption(tr!(
            "版本记录",
            "版本記錄",
            "Version history"
        )))
        .children(listing.history.iter().map(|entry| {
            div()
                .flex()
                .items_baseline()
                .gap(px(12.))
                .text_size(px(12.5))
                .child(
                    widgets::mono(div())
                        .flex_none()
                        .text_color(theme::ink())
                        .font_weight(FontWeight::MEDIUM)
                        .child(entry.version.clone()),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(11.5))
                        .text_color(theme::ink_3())
                        .child(text::channel_label(&entry.channel)),
                )
                .child(
                    widgets::mono(div())
                        .flex_none()
                        .text_size(px(11.5))
                        .text_color(theme::ink_3())
                        .child(text::updated_label(entry.published_at)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme::ink_2())
                        .child(crate::i18n::plugin(&entry.summary, &entry.summary_i18n).to_owned()),
                )
        }))
}
