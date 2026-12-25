//! 安装、更新与启用确认面板（设计文档 5.14 稿 P2）：盖在插件页上，列出代码执行告知、本机隔离方式、权限、依赖库、
//! 跟随上游声明与重合主机选择；点主按钮确认后发起安装、更新或启用。

use std::collections::{BTreeMap, BTreeSet};

use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Styled as _, Window, div, px,
};
use solen_app::plugin::{HostOverlap, Isolation, Permission, SandboxBackend};
use solen_app::{Accept, Inspection, InstallFrom};

use super::{Modal, PluginsView, text};
use crate::format;
use crate::theme;
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Toward};

/// 面板基准宽度与外侧最小留白。
const PANEL_WIDTH: f32 = 580.;
const PANEL_SIDE: f32 = 20.;

/// 盖在插件页上的确认面板状态。
pub(super) enum ConfirmModal {
    /// 首次安装、重装或从本地/GitHub 外部来源安装
    Install {
        from: InstallFrom,
        inspection: Inspection,
        sites: BTreeMap<String, String>,
        error: Option<String>,
    },
    /// 更新时多出权限或新出现重合主机
    Update {
        id: String,
        old_version: String,
        inspection: Inspection,
        new_permissions: Vec<Permission>,
        overlaps: Vec<HostOverlap>,
        sites: BTreeMap<String, String>,
        error: Option<String>,
    },
    /// 启用已停用插件时新出现重合主机
    Enable {
        id: String,
        overlaps: Vec<HostOverlap>,
        sites: BTreeMap<String, String>,
        error: Option<String>,
    },
}

impl PluginsView {
    /// 渲染当前盖在插件页上的模态面板（确认面板或外部安装面板）。
    pub(super) fn render_modal(&self, width: f32, cx: &Context<Self>) -> Option<impl IntoElement> {
        let modal = self.modal.as_ref()?;
        let panel_w = PANEL_WIDTH.min(width - 2. * PANEL_SIDE).max(320.);
        let panel = match modal {
            Modal::Confirm(confirm) => self.render_confirm_panel(confirm, panel_w, cx),
            Modal::External(external) => self.render_external_panel(external, panel_w, cx),
            Modal::Repos(repos) => self.render_repos_panel(repos, panel_w, cx),
        };
        Some(
            div()
                .id("plugins-modal-backdrop")
                .occlude()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .bg(theme::alpha(gpui_kit::black(), 0.62))
                .flex()
                .items_center()
                .justify_center()
                .p(px(PANEL_SIDE))
                .child(panel)
                .focus_trap("plugins-modal-trap", &self.modal_focus),
        )
    }

    fn render_confirm_panel(
        &self,
        confirm: &ConfirmModal,
        panel_w: f32,
        cx: &Context<Self>,
    ) -> Div {
        let (title, subtitle, body, primary_label, error) = match confirm {
            ConfirmModal::Install {
                inspection,
                sites,
                error,
                ..
            } => {
                let verb = if inspection.installed.is_some() {
                    tr!("重新安装", "重新安裝", "Reinstall")
                } else {
                    tr!("安装", "安裝", "Install")
                };
                let title = format!(
                    "{verb} {} {}",
                    crate::i18n::plugin(&inspection.name, &inspection.name_i18n),
                    inspection.version
                );
                let subtitle = inspection_subtitle(inspection);
                let body = self.render_inspection_body(
                    inspection,
                    &BTreeSet::new(),
                    &inspection.overlaps,
                    sites,
                    cx,
                );
                (title, Some(subtitle), body, verb, error.as_deref())
            }
            ConfirmModal::Update {
                old_version,
                inspection,
                new_permissions,
                overlaps,
                sites,
                error,
                ..
            } => {
                let title = if old_version.is_empty() {
                    tr_format!(
                        "更新 {} 至 {}",
                        "更新 {} 至 {}",
                        "Update {} to {}",
                        crate::i18n::plugin(&inspection.name, &inspection.name_i18n),
                        inspection.version
                    )
                } else {
                    tr_format!(
                        "更新 {}（{} → {}）",
                        "更新 {}（{} → {}）",
                        "Update {} ({} → {})",
                        crate::i18n::plugin(&inspection.name, &inspection.name_i18n),
                        old_version,
                        inspection.version
                    )
                };
                let subtitle = inspection_subtitle(inspection);
                let highlight: BTreeSet<Permission> = new_permissions.iter().copied().collect();
                let body = self.render_inspection_body(inspection, &highlight, overlaps, sites, cx);
                (
                    title,
                    Some(subtitle),
                    body,
                    tr!("确认更新", "確認更新", "Confirm update"),
                    error.as_deref(),
                )
            }
            ConfirmModal::Enable {
                id,
                overlaps,
                sites,
                error,
            } => {
                let name = self.plugin_name(id);
                let title = tr_format!("启用 {name}", "啟用 {name}", "Enable {name}");
                let body = vec![
                    widgets::note(
                        tr!("启用该插件后，以下网站将同时由多个已启用插件支持，请逐个选择默认使用的插件：", "啟用該外掛後，以下網站將同時由多個已啟用外掛支援，請逐個選擇預設使用的外掛：", "Enabling this plugin adds another handler for these sites. Choose a default for each."),
                        false,
                    )
                    .into_any_element(),
                    self.render_overlap_picker(overlaps, sites, cx)
                        .into_any_element(),
                ];
                (
                    title,
                    None,
                    body,
                    tr!("启用", "啟用", "Enable"),
                    error.as_deref(),
                )
            }
        };

        div()
            .w(px(panel_w))
            .max_h(px(640.))
            .p(px(26.))
            .flex()
            .flex_col()
            .gap(px(16.))
            .rounded(px(CONTAINER_RADIUS))
            .bg(theme::bg())
            .border_1()
            .border_color(theme::outline())
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(px(19.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .when_some(subtitle, |col, sub| {
                        col.child(
                            widgets::mono(div())
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .child(sub),
                        )
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .pr(px(6.))
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .children(body)
                    .overflow_y_scrollbar()
                    .id("confirm-modal-body"),
            )
            .when_some(error, |panel, msg| {
                panel.child(widgets::error_text(msg.to_owned()).flex_none())
            })
            .child(
                div()
                    .flex_none()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(theme::rule())
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(10.))
                    .child(
                        Button::new("confirm-cancel", tr!("取消", "取消", "Cancel"), Kind::Text)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.modal = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("confirm-accept", primary_label, Kind::Primary).on_click(
                            cx.listener(|this, _, window, cx| {
                                this.submit_confirm(window, cx);
                            }),
                        ),
                    ),
            )
    }

    fn render_inspection_body(
        &self,
        inspection: &Inspection,
        new_permissions: &BTreeSet<Permission>,
        overlaps: &[HostOverlap],
        sites: &BTreeMap<String, String>,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let mut items: Vec<AnyElement> = Vec::new();

        // 任意代码与本机运行隔离方式
        let (run_text, run_warn) = match inspection.isolation {
            Isolation::Isolated(SandboxBackend::MacosSeatbelt) => (
                tr!(
                    "插件是任意代码。在这台设备上将脱离本应用隐私授权链并以 Seatbelt 沙盒运行：只读运行时与插件包，仅可读写所属数据目录并访问网络。",
                    "外掛是任意程式碼。在這台裝置上將脫離本應用程式隱私授權鏈並以 Seatbelt 沙箱執行：唯讀執行階段與外掛包，僅可讀寫所屬資料目錄並存取網路。",
                    "Plugins run arbitrary code. On this device the subprocess runs outside Solen’s TCC privacy grant under a Seatbelt sandbox: read-only runtime and package, write access limited to its own data slot, plus outbound network."
                ),
                false,
            ),
            Isolation::Isolated(SandboxBackend::LinuxLandlock { .. }) => (
                tr!(
                    "插件是任意代码。在这台设备上将以 Landlock 沙盒隔离运行：只读运行时与插件包，仅可读写所属数据目录并访问网络。",
                    "外掛是任意程式碼。在這台裝置上將以 Landlock 沙箱隔離執行：唯讀執行階段與外掛包，僅可讀寫所屬資料目錄並存取網路。",
                    "Plugins run arbitrary code. On this device the subprocess runs under a Landlock sandbox: read-only runtime and package, write access limited to its own data slot, plus outbound network."
                ),
                false,
            ),
            Isolation::Isolated(SandboxBackend::WindowsRestrictedToken) => (
                tr!(
                    "插件是任意代码。在这台设备上将以低完整性受限令牌、最小目录权限与独立 Job Object 隔离运行：只读运行时与插件包，仅可读写所属数据目录并访问网络，无法访问其他账号、应用数据库与个人文件。",
                    "外掛是任意程式碼。在這台裝置上將以低完整性受限權杖、最小目錄權限與獨立 Job Object 隔離執行：唯讀執行階段與外掛包，僅可讀寫所屬資料目錄並存取網路，無法存取其他帳號、應用程式資料庫與個人檔案。",
                    "Plugins run arbitrary code. On this device the subprocess runs with a Low-IL Restricted Token, least-privilege folder ACLs and a dedicated Job Object: read-only runtime and package, write access limited to its own data slot, plus outbound network, blocking access to other accounts, Solen’s database and personal files."
                ),
                false,
            ),
            Isolation::Unisolated(_) => (
                if cfg!(windows) {
                    tr!(
                        "插件是任意代码。在这台设备上未启用沙盒隔离，文件与网络访问权限与本应用相同（子进程树仍由 Job Object 托管回收）。",
                        "外掛是任意程式碼。在這台裝置上未啟用沙箱隔離，檔案與網路存取權限與本應用程式相同（子行程樹仍由 Job Object 託管回收）。",
                        "Plugins run arbitrary code. On this device the plugin runs without a sandbox and has the same file and network privileges as Solen (subprocess trees are still managed via a Job Object)."
                    )
                } else {
                    tr!(
                        "插件是任意代码。在这台设备上未启用沙盒隔离，运行权限与本应用相同。",
                        "外掛是任意程式碼。在這台裝置上未啟用沙箱隔離，執行權限與本應用程式相同。",
                        "Plugins run arbitrary code. On this device the plugin runs without a sandbox and has the same privileges as Solen."
                    )
                },
                true,
            ),
        };
        items.push(
            div()
                .px(px(12.))
                .py(px(10.))
                .rounded(px(CONTROL_RADIUS))
                .bg(if run_warn {
                    theme::alpha(theme::warn(), 0.08)
                } else {
                    theme::wash()
                })
                .border_1()
                .border_color(if run_warn {
                    theme::alpha(theme::warn(), 0.35)
                } else {
                    theme::rule()
                })
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(widgets::note(run_text, run_warn))
                .child(widgets::caption(tr_format!(
                    "运行方式：{}",
                    "執行方式：{}",
                    "Isolation · {}",
                    crate::i18n::isolation(inspection.isolation)
                )))
                .into_any_element(),
        );

        if !inspection.ops.is_empty() || inspection.provides.is_some() {
            items.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(widgets::caption(tr!(
                        "接入与能力",
                        "接入與能力",
                        "Capabilities"
                    )))
                    .child(widgets::note(
                        text::capabilities_summary(inspection.provides.as_ref(), &inspection.ops),
                        false,
                    ))
                    .into_any_element(),
            );
        }

        // 权限清单
        let perms_block = if inspection.permissions.is_empty() {
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(widgets::caption(tr!(
                    "申请的权限",
                    "申請的權限",
                    "Requested permissions"
                )))
                .child(widgets::note(
                    tr!(
                        "未申请额外权限",
                        "未申請額外權限",
                        "No additional permissions"
                    ),
                    false,
                ))
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(widgets::caption(tr!(
                    "申请的权限",
                    "申請的權限",
                    "Requested permissions"
                )))
                .children(inspection.permissions.iter().map(|perm| {
                    let is_new = new_permissions.contains(perm);
                    let prefix = if is_new {
                        tr!("【新增】", "【新增】", "New · ")
                    } else {
                        "• "
                    };
                    widgets::note(
                        format!("{prefix}{}", text::permission_detail(*perm)),
                        is_new || *perm == Permission::BrowserCookies,
                    )
                }))
        };
        items.push(perms_block.into_any_element());

        // 依赖库
        let deps_text = match inspection.dependencies {
            Some((0, _)) => {
                tr!("无额外依赖库", "無額外相依套件", "No extra dependencies").to_owned()
            }
            Some((count, size)) => tr_format!(
                "需要安装 {count} 个依赖库，约 {}",
                "需要安裝 {count} 個相依套件，約 {}",
                "Dependencies to install · {count} (about {})",
                format::bytes(size)
            ),
            None => tr!(
                "依赖库信息暂不可用",
                "相依套件資訊暫不可用",
                "Dependency details unavailable"
            )
            .to_owned(),
        };
        items.push(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(widgets::caption(tr!("依赖库", "相依套件", "Dependencies")))
                .child(widgets::note(deps_text, false))
                .into_any_element(),
        );

        // 跟随上游发版提示
        if let Some(pkg) = &inspection.follow {
            items.push(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(CONTROL_RADIUS))
                    .bg(theme::alpha(theme::warn(), 0.08))
                    .border_1()
                    .border_color(theme::alpha(theme::warn(), 0.35))
                    .child(widgets::note(
                        tr_format!("{pkg} 的新版本自动上架，不经仓库维护者审阅。", "{pkg} 的新版本自動上架，不經儲存庫維護者審閱。", "New releases of {pkg} are published automatically without review by repository maintainers."),
                        true,
                    ))
                    .into_any_element(),
            );
        }

        // 重合主机选择
        if !overlaps.is_empty() {
            items.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(widgets::caption(tr!(
                        "以下网站与已启用插件重合，请选择默认插件",
                        "以下網站與已啟用外掛重合，請選擇預設外掛",
                        "Other plugins support these sites. Choose a default for each."
                    )))
                    .child(self.render_overlap_picker(overlaps, sites, cx))
                    .into_any_element(),
            );
        }

        items
    }

    /// 确认面板中的重合主机逐项选择器。
    fn render_overlap_picker(
        &self,
        overlaps: &[HostOverlap],
        sites: &BTreeMap<String, String>,
        cx: &Context<Self>,
    ) -> Div {
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .children(overlaps.iter().map(|overlap| {
                let host = overlap.pattern.as_pattern_str();
                let current = sites.get(&host).map(String::as_str).unwrap_or("");
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(CONTROL_RADIUS))
                    .bg(theme::wash())
                    .border_1()
                    .border_color(theme::rule())
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        widgets::mono(div())
                            .text_size(px(12.5))
                            .text_color(theme::warn())
                            .child(host.clone()),
                    )
                    .child(div().flex().flex_wrap().gap(px(6.)).children(
                        overlap.plugins.iter().map(|candidate| {
                            let host_key = host.clone();
                            let pick = candidate.clone();
                            let label = self.plugin_name(candidate);
                            widgets::chip(
                                format!("confirm-site-{host}-{candidate}"),
                                label,
                                current == candidate,
                                Toward::Right,
                                cx.listener(move |this, _, _, cx| {
                                    this.set_confirm_site(&host_key, &pick);
                                    cx.notify();
                                }),
                            )
                            .h(px(26.))
                            .px(px(10.))
                            .text_size(px(12.))
                        }),
                    ))
            }))
    }

    fn set_confirm_site(&mut self, host: &str, plugin: &str) {
        if let Some(Modal::Confirm(confirm)) = &mut self.modal {
            let sites = match confirm.as_mut() {
                ConfirmModal::Install { sites, .. }
                | ConfirmModal::Update { sites, .. }
                | ConfirmModal::Enable { sites, .. } => sites,
            };
            sites.insert(host.to_owned(), plugin.to_owned());
        }
    }

    fn submit_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let result = match self.modal.as_ref() {
            Some(Modal::Confirm(confirm)) => match confirm.as_ref() {
                ConfirmModal::Install {
                    from,
                    inspection,
                    sites,
                    ..
                } => {
                    let id = inspection.id.clone();
                    let repo = match &inspection.source {
                        solen_app::PluginSource::Repo { repository, .. } => {
                            Some(repository.clone())
                        }
                        _ => None,
                    };
                    let accept = Accept {
                        permissions: inspection.permissions.clone(),
                        sites: sites.clone(),
                    };
                    self.tasks
                        .read(cx)
                        .service()
                        .install_plugin(&id, from.clone(), accept)
                        .map(|()| (id, repo))
                }
                ConfirmModal::Update {
                    id,
                    inspection,
                    sites,
                    ..
                } => {
                    let id = id.clone();
                    let repo = match &inspection.source {
                        solen_app::PluginSource::Repo { repository, .. } => {
                            Some(repository.clone())
                        }
                        _ => None,
                    };
                    let accept = Accept {
                        permissions: inspection.permissions.clone(),
                        sites: sites.clone(),
                    };
                    self.tasks
                        .read(cx)
                        .service()
                        .update_plugin(&id, accept)
                        .map(|()| (id, repo))
                }
                ConfirmModal::Enable { id, sites, .. } => {
                    let id = id.clone();
                    self.tasks
                        .read(cx)
                        .service()
                        .set_plugin_enabled(&id, true, sites)
                        .map(|()| (id, None))
                }
            },
            _ => return,
        };
        match result {
            Ok((id, repo)) => {
                self.modal = None;
                self.detail_error = None;
                self.pick_selected(id, repo, window, cx);
            }
            Err(error) => {
                if let Some(Modal::Confirm(confirm)) = &mut self.modal {
                    let slot = match confirm.as_mut() {
                        ConfirmModal::Install { error, .. }
                        | ConfirmModal::Update { error, .. }
                        | ConfirmModal::Enable { error, .. } => error,
                    };
                    *slot = Some(crate::i18n::error(&error));
                }
                cx.notify();
            }
        }
    }
}

fn inspection_subtitle(inspection: &Inspection) -> String {
    let mut parts = vec![text::source_label(&inspection.source)];
    if let Some(commit) = &inspection.commit {
        parts.push(tr_format!(
            "提交 {}",
            "提交 {}",
            "Commit {}",
            text::short_commit(commit)
        ));
    }
    if let Some(author) = &inspection.author {
        parts.push(tr_format!("作者 {author}", "作者 {author}", "By {author}"));
    }
    parts.join(" · ")
}
