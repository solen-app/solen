//! 「更新与关于」一组：自动检查更新、新版本的下载与安装、版本与第三方声明。

use std::path::PathBuf;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Div, IntoElement as _, ParentElement as _, PathPromptOptions, Styled as _, div, px,
};

use super::{SettingsView, row};
use crate::updates::UpdateState;
use crate::widgets::{self, Button, Kind, Stat, Toward};

/// 随安装包附上的第三方声明目录（打包时由 cargo-packager 当作资源放进，见 apps/desktop/Cargo.toml）：macOS 在
/// `.app/Contents/Resources/LICENSES`，Windows 在程序旁的 `LICENSES`，Linux 在 `/usr/lib/<程序名>/LICENSES`（deb）。找不到（从源码直接运行）时为原因。
fn installed_notices() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|error| {
        tr_format!(
            "无法确定程序的位置：{error}",
            "無法確定程式的位置：{error}",
            "Could not locate the executable. {error}"
        )
    })?;
    let beside = exe.parent().ok_or(tr!(
        "程序没有所在的目录",
        "程式沒有所在的目錄",
        "The executable has no parent folder"
    ))?;
    let folder = if cfg!(target_os = "macos") {
        beside.join("../Resources/LICENSES")
    } else if cfg!(target_os = "windows") {
        beside.join("LICENSES")
    } else {
        let name = exe.file_name().ok_or(tr!(
            "程序没有文件名",
            "程式沒有檔案名",
            "The executable has no file name"
        ))?;
        beside.join("../lib").join(name).join("LICENSES")
    };
    if folder.join("NOTICE.txt").is_file() {
        Ok(folder)
    } else {
        Err(tr!(
            "这不是安装包里的程序，第三方声明在源码的 apps/desktop/LICENSES 下",
            "這不是安裝包裡的程式，第三方聲明在原始碼的 apps/desktop/LICENSES 下",
            "For development builds, see apps/desktop/LICENSES in the source tree."
        )
        .to_owned())
    }
}

impl SettingsView {
    /// 换三档更新策略：存进了才选中（见 [`crate::updates::Updates::follow`]）。
    fn pick_update_mode(&mut self, mode: solen_app::UpdateMode, cx: &mut Context<Self>) {
        self.updates_error = self
            .tasks
            .read(cx)
            .service()
            .set_update_mode(mode)
            .err()
            .map(|error| crate::i18n::error(&error));
        cx.notify();
    }

    /// 更新一行：三档策略切换，与查到的新版本、下载与安装到了哪一步。
    pub(super) fn render_updates(&self, cx: &mut Context<Self>) -> Div {
        let (mode, state, restarting, restart_after_queue, managed_by) = {
            let updates = self.updates.read(cx);
            (
                updates.mode(),
                updates.state().clone(),
                updates.restarting(),
                updates.restart_after_queue(),
                updates.managed_by().cloned(),
            )
        };
        let busy = self.tasks.read(cx).busy();
        let chips = div()
            .flex()
            .flex_wrap()
            .gap(px(8.))
            .child(widgets::chip(
                "update-auto-prepare",
                tr!("自动预下载更新", "自動預先下載更新", "Auto-prepare updates"),
                mode == solen_app::UpdateMode::AutoPrepare,
                Toward::Right,
                cx.listener(|this, _, _, cx| {
                    this.pick_update_mode(solen_app::UpdateMode::AutoPrepare, cx)
                }),
            ))
            .child(widgets::chip(
                "update-notify-only",
                tr!("仅提示不自动下载", "僅提示不自動下載", "Notify only"),
                mode == solen_app::UpdateMode::NotifyOnly,
                Toward::Right,
                cx.listener(|this, _, _, cx| {
                    this.pick_update_mode(solen_app::UpdateMode::NotifyOnly, cx)
                }),
            ))
            .child(widgets::chip(
                "update-manual",
                tr!("不自动检查", "不自動檢查", "Manual only"),
                mode == solen_app::UpdateMode::Manual,
                Toward::Right,
                cx.listener(|this, _, _, cx| {
                    this.pick_update_mode(solen_app::UpdateMode::Manual, cx)
                }),
            ));
        let check = |cx: &mut Context<Self>| {
            Button::new(
                "update-check",
                tr!("检查更新", "檢查更新", "Check for updates"),
                Kind::Secondary,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.updates.update(cx, |updates, cx| updates.check(cx));
            }))
            .into_any_element()
        };
        let install = |label: &'static str, cx: &mut Context<Self>| {
            Button::new("update-install", label, Kind::Primary)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.updates.update(cx, |updates, cx| updates.install(cx));
                }))
                .into_any_element()
        };
        let page = |url: &hs_m3u8_core::Url, label: &'static str, cx: &mut Context<Self>| {
            let url = url.to_string();
            Button::new("update-page", label, Kind::Secondary)
                .on_click(cx.listener(move |_, _, _, cx| cx.open_url(&url)))
                .into_any_element()
        };
        let mut lines: Vec<gpui_kit::AnyElement> = Vec::new();
        let mut buttons: Vec<gpui_kit::AnyElement> = Vec::new();
        match &state {
            UpdateState::Idle => buttons.push(check(cx)),
            UpdateState::Checking => lines.push(
                widgets::caption(tr!("正在检查…", "正在檢查…", "Checking…")).into_any_element(),
            ),
            UpdateState::Latest => {
                lines.push(
                    widgets::caption(tr!("已是最新", "已是最新", "Up to date")).into_any_element(),
                );
                buttons.push(check(cx));
            }
            UpdateState::Available(release) => {
                lines.push(
                    widgets::stats(
                        vec![Stat::new(
                            tr!("新版本", "新版本", "New version"),
                            release.version.to_string(),
                        )],
                        1,
                    )
                    .into_any_element(),
                );
                if let Some(managed) = &managed_by {
                    lines.push(widgets::caption(upgrade_hint(managed)).into_any_element());
                    if let Some(command) = managed.upgrade_command() {
                        buttons.push(
                            Button::new(
                                "update-copy-command",
                                tr!("复制升级命令", "複製升級指令", "Copy upgrade command"),
                                Kind::Primary,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                crate::clipboard::write_text(command.to_owned(), cx);
                                this.tasks.update(cx, |tasks, cx| {
                                    tasks.tell(
                                        tr_format!(
                                            "已复制升级命令：{command}",
                                            "已複製升級指令：{command}",
                                            "Copied {command}"
                                        ),
                                        cx,
                                    );
                                });
                            }))
                            .into_any_element(),
                        );
                    }
                } else {
                    match &release.package {
                        Some(package) => {
                            lines.push(
                                widgets::caption(tr_format!("下载 {}；安装时重启应用，运行中的任务会暂停，重启后需手动继续", "下載 {}；安裝時重新啟動應用程式，執行中的任務會暫停，重新啟動後需手動繼續", "Download {} and restart Solen. Active tasks will pause. Resume them manually after restarting.",
                                    crate::format::bytes(package.size)
                                ))
                                .into_any_element(),
                            );
                            buttons.push(install(
                                tr!("更新并重启", "更新並重新啟動", "Update and restart"),
                                cx,
                            ));
                        }
                        None => lines.push(
                            widgets::caption(tr!(
                                "此平台不支持自动更新，请到下载页下载新版本",
                                "此平台不支援自動更新，請到下載頁下載新版本",
                                "Download the new version manually on this platform."
                            ))
                            .into_any_element(),
                        ),
                    }
                }
                buttons.push(page(
                    &release.page,
                    tr!("更新内容", "更新內容", "Release notes"),
                    cx,
                ));
            }
            UpdateState::Downloading {
                release,
                received,
                silent,
            } => {
                let total = release.package.as_ref().map_or(0, |package| package.size);
                lines.push(
                    widgets::caption(if *silent {
                        tr_format!(
                            "后台预下载 {}：{} / {}",
                            "背景預先下載 {}：{} / {}",
                            "Preparing {} in background · {} / {}",
                            release.version,
                            crate::format::bytes(*received),
                            crate::format::bytes(total)
                        )
                    } else {
                        tr_format!(
                            "下载 {}：{} / {}",
                            "下載 {}：{} / {}",
                            "Downloading {} · {} / {}",
                            release.version,
                            crate::format::bytes(*received),
                            crate::format::bytes(total)
                        )
                    })
                    .into_any_element(),
                );
            }
            UpdateState::Ready(release) => {
                let version = release.version;
                lines.push(
                    widgets::caption(if restart_after_queue {
                        tr_format!(
                            "v{version} 已通过离线签名校验，将在当前队列完成后自动重启更新",
                            "v{version} 已通過離線簽章驗證，將於目前佇列完成後自動重新啟動更新",
                            "v{version} verified offline. Solen will restart automatically after the queue finishes."
                        )
                    } else {
                        tr_format!(
                            "v{version} 已在后台下载并完成离线签名校验，重启即可生效",
                            "v{version} 已於背景下載並完成離線簽章驗證，重新啟動即可生效",
                            "v{version} downloaded and verified offline. Restart to apply."
                        )
                    })
                    .into_any_element(),
                );
                if busy > 0 {
                    buttons.push(
                        Button::new(
                            "update-after-queue",
                            if restart_after_queue {
                                tr!(
                                    "取消队列完成后重启",
                                    "取消佇列完成後重新啟動",
                                    "Cancel restart after queue"
                                )
                            } else {
                                tr!(
                                    "当前队列完成后重启更新",
                                    "目前佇列完成後重新啟動更新",
                                    "Restart after queue"
                                )
                            },
                            Kind::Primary,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.updates.update(cx, |updates, cx| {
                                updates.set_restart_after_queue(!restart_after_queue, cx);
                            });
                        }))
                        .into_any_element(),
                    );
                    buttons.push(
                        Button::new(
                            "update-restart-now",
                            tr!(
                                "立即暂停并重启",
                                "立即暫停並重新啟動",
                                "Pause & restart now"
                            ),
                            Kind::Secondary,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.updates.update(cx, |updates, cx| {
                                updates.pause_tasks_and_restart_ready(cx)
                            });
                        }))
                        .into_any_element(),
                    );
                } else {
                    buttons.push(
                        Button::new(
                            "update-restart",
                            tr!("立即重启更新", "立即重新啟動更新", "Restart to update"),
                            Kind::Primary,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.updates
                                .update(cx, |updates, cx| updates.apply_ready_and_restart(cx));
                        }))
                        .into_any_element(),
                    );
                }
                buttons.push(page(
                    &release.page,
                    tr!("更新内容", "更新內容", "Release notes"),
                    cx,
                ));
            }
            UpdateState::Installing(version) => {
                lines.push(
                    widgets::caption(tr_format!(
                        "正在安装 {version}",
                        "正在安裝 {version}",
                        "Installing {version}"
                    ))
                    .into_any_element(),
                );
            }
            UpdateState::Installed(version) => {
                lines.push(
                    widgets::caption(match (restarting, solen_app::INSTALLED_BEFORE_RESTART) {
                        (true, _) => tr_format!(
                            "{version}：退出后打开新版本",
                            "{version}：結束後開啟新版本",
                            "Open {version} after quitting"
                        ),
                        (false, true) => tr_format!(
                            "{version} 已安装，重启后生效",
                            "{version} 已安裝，重新啟動後生效",
                            "{version} installed. Restart to apply."
                        ),
                        (false, false) => tr_format!(
                            "{version} 已下载并校验，重启时安装",
                            "{version} 已下載並驗證，重新啟動時安裝",
                            "{version} verified. It will install on restart."
                        ),
                    })
                    .into_any_element(),
                );
                if !restarting {
                    buttons.push(
                        Button::new(
                            "update-restart",
                            tr!("立即重启", "立即重新啟動", "Restart now"),
                            Kind::Primary,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.updates
                                .update(cx, |updates, cx| updates.restart_now(cx));
                        }))
                        .into_any_element(),
                    );
                }
            }
            UpdateState::Stranded(reason) => {
                lines.push(widgets::error_text(reason.clone()).into_any_element());
            }
            UpdateState::Failed { release, reason } => {
                lines.push(widgets::error_text(crate::i18n::error(reason)).into_any_element());
                match release {
                    Some(release) => {
                        if managed_by.is_none() && release.package.is_some() {
                            buttons.push(install(tr!("重试", "重試", "Retry"), cx));
                        }
                        buttons.push(page(
                            &release.page,
                            tr!("前往下载页", "前往下載頁", "Download page"),
                            cx,
                        ));
                    }
                    None => buttons.push(check(cx)),
                }
            }
        }
        let subtitle = match &managed_by {
            Some(managed) => tr_format!(
                "由 {} 管理安装与升级 · 前台匿名订阅实时更新广播，使用「下载」中的代理设置",
                "由 {} 管理安裝與升級 · 前景匿名訂閱即時更新廣播，使用「下載」中的代理伺服器設定",
                "Managed by {} · Subscribes to anonymous live release notices using your download proxy.",
                source_name(managed)
            ),
            None => tr!(
                "前台匿名订阅实时更新广播，经官网边缘加速下载（回退 GitHub）并强制离线验签；退居托盘自动断连",
                "前景匿名訂閱即時更新廣播，經官網邊緣加速下載（回退 GitHub）並強制離線驗簽；收起至系統列自動中斷",
                "Anonymous live update notices while open (disconnects in tray). Downloads via edge mirror with GitHub fallback and mandatory offline minisign verification."
            )
            .to_owned(),
        };
        row(
            tr!("更新", "更新", "Update"),
            Some(subtitle.as_str()),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(chips)
                .children(lines)
                .children(self.updates_error.clone().map(widgets::error_text))
                .when(!buttons.is_empty(), |content| {
                    content.child(div().flex().flex_wrap().gap(px(8.)).children(buttons))
                }),
        )
    }

    /// 在访达（资源管理器、文件管理器）里打开随安装包附上的第三方声明目录；不是从安装包运行时写明原因。
    fn open_notices(&mut self, cx: &mut Context<Self>) {
        match installed_notices() {
            Ok(folder) => {
                self.notices_error = None;
                cx.open_with_system(&folder);
            }
            Err(reason) => self.notices_error = Some(reason),
        }
        cx.notify();
    }

    /// 在访达（资源管理器、文件管理器）里打开应用数据目录；不存在时写明原因。
    fn open_data_dir(&mut self, cx: &mut Context<Self>) {
        let dir = self.tasks.read(cx).data_dir().to_path_buf();
        if dir.is_dir() {
            self.data_dir_error = None;
            cx.open_with_system(&dir);
        } else {
            self.data_dir_error = Some(tr_format!(
                "数据目录不存在：{}",
                "資料目錄不存在：{}",
                "Data folder missing · {}",
                dir.display()
            ));
        }
        cx.notify();
    }

    /// 「数据目录」一行：显示任务库、插件与内置网页数据所在目录并提供打开按钮。
    pub(super) fn render_data_dir(&self, cx: &mut Context<Self>) -> Div {
        let path = crate::format::path(self.tasks.read(cx).data_dir(), self.home.as_deref());
        row(
            tr!("数据目录", "資料目錄", "Data folder"),
            Some(tr!(
                "任务库、插件、崩溃日志与内置网页数据存放于此",
                "任務庫、外掛、崩潰日誌與內建網頁資料存放於此",
                "Stores tasks, plugins, crash logs and browser data"
            )),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(widgets::field(path).flex_1())
                        .child(
                            Button::new(
                                "settings-data-dir",
                                tr!("打开", "開啟", "Open"),
                                Kind::Secondary,
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.open_data_dir(cx))),
                        ),
                )
                .children(self.data_dir_error.clone().map(widgets::error_text)),
        )
    }

    /// 选择目标目录并在后台导出脱敏后的诊断包（`.zip`）。
    fn export_diagnostics(&mut self, cx: &mut Context<Self>) {
        if self.diagnostics_busy {
            return;
        }
        self.diagnostics_busy = true;
        self.diagnostics_error = None;
        cx.notify();
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("导出到此目录", "匯出至此目錄", "Export here").into()),
        });
        let handle = solen_app::Handle::clone(self.tasks.read(cx).service());
        let context = solen_app::DiagnosticsContext {
            portable: Some(self.tasks.read(cx).portable()),
            managed_by: self.updates.read(cx).managed_by().cloned(),
            renderer: Some(crate::backdrop::renderer_summary()),
            home_dir: self.home.clone(),
            extra_logs: Vec::new(),
        };
        cx.spawn(async move |this, cx| {
            let picked = picked.await;
            let folder = match picked {
                Ok(Ok(Some(mut paths))) if !paths.is_empty() => paths.swap_remove(0),
                Ok(Ok(_)) => {
                    let _closed = this.update(cx, |this, cx| {
                        this.diagnostics_busy = false;
                        cx.notify();
                    });
                    return;
                }
                Ok(Err(error)) => {
                    let _closed = this.update(cx, |this, cx| {
                        this.diagnostics_busy = false;
                        this.diagnostics_error = Some(tr_format!(
                            "无法打开目录选择：{error}",
                            "無法開啟目錄選擇：{error}",
                            "Could not open the folder picker. {error}"
                        ));
                        cx.notify();
                    });
                    return;
                }
                Err(_) => {
                    let _closed = this.update(cx, |this, cx| {
                        this.diagnostics_busy = false;
                        this.diagnostics_error = Some(
                            tr!(
                                "目录选择没有返回结果",
                                "目錄選擇沒有回傳結果",
                                "The folder picker did not respond"
                            )
                            .to_owned(),
                        );
                        cx.notify();
                    });
                    return;
                }
            };
            let dest = folder.join(solen_app::default_diagnostics_filename());
            let result = cx
                .background_executor()
                .spawn(async move { handle.export_diagnostics(&dest, context) })
                .await;
            let _closed = this.update(cx, |this, cx| {
                this.diagnostics_busy = false;
                match result {
                    Ok(report) => {
                        let shown = crate::format::path(&report.path, this.home.as_deref());
                        this.diagnostics_exported = Some(report);
                        this.diagnostics_error = None;
                        this.tasks.update(cx, |tasks, cx| {
                            tasks.tell(
                                tr_format!(
                                    "已导出诊断包：{shown}",
                                    "已匯出診斷包：{shown}",
                                    "Diagnostics exported to {shown}"
                                ),
                                cx,
                            );
                        });
                    }
                    Err(error) => {
                        this.diagnostics_error = Some(crate::i18n::error(&error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 「诊断包」一行：导出脱敏后的环境、配置、日志与失败摘要。
    pub(super) fn render_diagnostics(&self, cx: &mut Context<Self>) -> Div {
        let export_label = if self.diagnostics_busy {
            tr!("正在导出…", "正在匯出…", "Exporting…")
        } else {
            tr!("导出诊断包", "匯出診斷包", "Export diagnostics")
        };
        let mut buttons = div().flex().flex_wrap().gap(px(8.)).child(
            Button::new("settings-export-diagnostics", export_label, Kind::Secondary)
                .disabled(self.diagnostics_busy)
                .on_click(cx.listener(|this, _, _, cx| this.export_diagnostics(cx))),
        );
        if let Some(report) = &self.diagnostics_exported {
            let reveal_path = report.path.clone();
            let reveal_label = if cfg!(target_os = "macos") {
                tr!("在访达中显示", "在 Finder 中顯示", "Reveal in Finder")
            } else if cfg!(target_os = "windows") {
                tr!("在资源管理器中显示", "在檔案總管中顯示", "Show in Explorer")
            } else {
                tr!("在文件管理器中显示", "在檔案管理器中顯示", "Show in folder")
            };
            buttons = buttons.child(
                Button::new("settings-reveal-diagnostics", reveal_label, Kind::Secondary)
                    .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&reveal_path))),
            );
        }
        let exported_note = self.diagnostics_exported.as_ref().map(|report| {
            let shown = crate::format::path(&report.path, self.home.as_deref());
            widgets::caption(tr_format!(
                "已导出：{shown}（{}）",
                "已匯出：{shown}（{}）",
                "Exported to {shown} ({})",
                crate::format::bytes(report.bytes)
            ))
        });
        row(
            tr!("诊断包", "診斷包", "Diagnostics"),
            Some(tr!(
                "运行日志仅驻留内存，不向磁盘写入明文日志；点击导出脱敏诊断包（含环境、配置、日志与失败摘要，不含账号会话与凭据）",
                "執行日誌僅駐留記憶體，不向磁碟寫入明文日誌；點擊匯出去識別化診斷包（含環境、設定、日誌與失敗摘要，不含帳號工作階段與憑證）",
                "Runtime logs stay in memory and are not written to disk in plain text. Click to export a redacted bundle (environment, settings, logs and failures; excludes sessions and credentials)."
            )),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(buttons)
                .children(exported_note)
                .children(self.diagnostics_error.clone().map(widgets::error_text)),
        )
    }

    /// 「关于」一行：版本、当前渲染模式（软件渲染或降级时写明渲染器详情）与第三方声明。
    pub(super) fn render_about(&self, cx: &mut Context<Self>) -> Div {
        let renderer = crate::backdrop::renderer_summary();
        let renderer_note = if renderer.software {
            let detail_zh = renderer
                .detail
                .as_deref()
                .filter(|d| !d.is_empty())
                .map(|d| format!("（{d}）"))
                .unwrap_or_default();
            let detail_en = renderer
                .detail
                .as_deref()
                .filter(|d| !d.is_empty())
                .map(|d| format!(" ({d})"))
                .unwrap_or_default();
            Some(tr_format!(
                "渲染模式：软件渲染{detail_zh} · 已使用静态背景",
                "渲染模式：軟體渲染{detail_zh} · 已使用靜態背景",
                "Renderer: Software{detail_en} · Static background active"
            ))
        } else {
            renderer
                .detail
                .as_deref()
                .filter(|d| !d.is_empty())
                .map(|detail| {
                    tr_format!(
                        "渲染模式：静态背景（{detail}）",
                        "渲染模式：靜態背景（{detail}）",
                        "Renderer: Static background ({detail})"
                    )
                })
        };
        row(
            tr!("关于", "關於", "About"),
            None,
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .text_size(px(15.))
                                .child(concat!("Solen ", env!("CARGO_PKG_VERSION"))),
                        )
                        .child(
                            Button::new(
                                "settings-notices",
                                tr!("第三方声明", "第三方聲明", "Third-party notices"),
                                Kind::Secondary,
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.open_notices(cx))),
                        ),
                )
                .children(renderer_note.map(widgets::caption))
                .children(self.notices_error.clone().map(widgets::error_text)),
        )
    }
}

fn source_name(managed: &solen_app::ManagedBy) -> &str {
    use solen_app::ManagedBy;
    match managed {
        ManagedBy::Portable => tr!("便携版", "可攜版", "Portable"),
        ManagedBy::Deb => tr!(".deb 软件包", ".deb 套件", ".deb package"),
        ManagedBy::Rpm => tr!(".rpm 软件包", ".rpm 套件", ".rpm package"),
        ManagedBy::Flatpak => "Flatpak",
        ManagedBy::Unknown => tr!(
            "外部包管理器",
            "外部套件管理員",
            "an external package manager"
        ),
        ManagedBy::Scoop | ManagedBy::Homebrew | ManagedBy::Other(_) => managed.label(),
    }
}

fn upgrade_hint(managed: &solen_app::ManagedBy) -> String {
    use solen_app::ManagedBy;
    if let Some(cmd) = managed.upgrade_command() {
        return tr_format!("运行 {cmd} 升级", "執行 {cmd} 升級", "Run {cmd} to update.");
    }
    match managed {
        ManagedBy::Portable => tr!(
            "下载新版压缩包并替换程序文件，保留 data 目录",
            "下載新版壓縮檔並替換程式檔案，保留 data 目錄",
            "Replace the program files with the new archive’s contents. Keep the data folder."
        )
        .to_owned(),
        ManagedBy::Deb | ManagedBy::Rpm => tr!(
            "下载新版软件包或通过系统包管理器升级",
            "下載新版套件或透過系統套件管理員升級",
            "Download the new package or use your system package manager."
        )
        .to_owned(),
        _ => tr_format!(
            "请通过 {} 更新",
            "請透過 {} 更新",
            "Update through {}.",
            source_name(managed)
        ),
    }
}
