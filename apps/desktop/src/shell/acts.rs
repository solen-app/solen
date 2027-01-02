//! 舞台操作一行里的按钮：写什么、点了做什么。

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, px,
};
use solen_app::{Action, Answer, PluginState, Status, TaskId};

use super::Shell;
use crate::stage::{Act, MoreItem, Rank};
use crate::tasks::{Amount, Row, folder, main_output, resume_label};
use crate::widgets::{Button, CONTAINER_RADIUS, Kind, Size};
use crate::{format, theme};

/// 在后台线程中用系统默认程序打开媒体文件并检测立即失败（如 Linux 缺少默认 `video/mp4` 关联应用导致 `xdg-open`
/// 短时内返回非 0 退出码）。
/// - `stderr` 由独立排空线程持续读取至 EOF（仅留前 4 KiB 供错误首行提取，剩余直接丢弃），避免读端关闭引发
///   SIGPIPE 误杀子播放器，也避免 64 KiB 管道缓冲写满死锁；
/// - `child.wait()` 始终由独立回收线程完成，杜绝超时返回后残留 `<defunct>` 僵尸进程；
/// - 1.5s 观察窗口内未退出视为播放器已正常拉起运行，立即返回 `Ok(())` 不阻塞界面；非 0 退出时最多等 150ms
///   收集已读 stderr，不被孙进程继承管道永久阻塞。
#[cfg(not(target_os = "windows"))]
fn launch_media_file_unix(path: &std::path::Path) -> Result<(), String> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut child = Command::new(program)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("{program}: {error}"))?;

    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let (eof_tx, eof_rx) = mpsc::channel::<()>();
    if let Some(mut pipe) = child.stderr.take() {
        let shared = Arc::clone(&stderr_buf);
        let _ = std::thread::Builder::new()
            .name("play-stderr-drain".to_owned())
            .spawn(move || {
                const MAX_CAPTURE: usize = 4096;
                let mut chunk = [0u8; 512];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Ok(mut guard) = shared.lock()
                                && guard.len() < MAX_CAPTURE
                            {
                                let take = n.min(MAX_CAPTURE - guard.len());
                                guard.extend_from_slice(&chunk[..take]);
                            }
                        }
                    }
                }
                let _ = eof_tx.send(());
            });
    } else {
        let _ = eof_tx.send(());
    }

    let (exit_tx, exit_rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("play-reaper".to_owned())
        .spawn(move || {
            let status = child.wait();
            let _ = exit_tx.send(status);
        });

    match exit_rx.recv_timeout(Duration::from_millis(1500)) {
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(()),
        Err(mpsc::RecvTimeoutError::Disconnected) => Ok(()),
        Ok(Err(error)) => Err(format!("{program}: {error}")),
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => {
            let _ = eof_rx.recv_timeout(Duration::from_millis(150));
            let captured = stderr_buf
                .lock()
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            let detail = captured.lines().next().unwrap_or("").trim();
            if detail.is_empty() {
                Err(match status.code() {
                    Some(code) => format!("{program} exit {code}"),
                    None => format!("{program} terminated"),
                })
            } else {
                Err(detail.to_owned())
            }
        }
    }
}

/// 在文件管理器里显示输出，各平台的叫法。
fn reveal() -> &'static str {
    if cfg!(target_os = "macos") {
        tr!("在访达中显示", "在 Finder 中顯示", "Show in Finder")
    } else if cfg!(target_os = "windows") {
        tr!("在资源管理器中显示", "在檔案總管中顯示", "Show in Explorer")
    } else {
        tr!("在文件夹中显示", "在資料夾中顯示", "Show in folder")
    }
}

impl Shell {
    /// 操作一行里的一个按钮。
    pub(super) fn act(&self, row: &Row, act: Act, cx: &Context<Self>) -> AnyElement {
        let id = row.task.id;
        let button = match &act {
            Act::Do(Action::Play, rank) => {
                return self.render_play_split_button(
                    row,
                    true,
                    *rank == Rank::Primary,
                    *rank == Rank::Primary,
                    cx,
                );
            }
            Act::Do(action, rank) => {
                return self.action(row, *action, *rank, cx).into_any_element();
            }
            Act::More(items) => return self.more(row, items.clone(), cx),
            Act::MediaProcess => return self.render_media_process_split_button(row, cx),
            Act::RetryDirectProxy => Button::new(
                "retry-direct-proxy",
                tr!("改用直连重试", "改用直接連線重試", "Retry directly"),
                Kind::Secondary,
            ),
            Act::LocateOutput => Button::new(
                "locate-output",
                tr!("定位文件…", "定位檔案…", "Locate file…"),
                Kind::Secondary,
            ),
            Act::RecheckOutput => Button::new(
                "check-output",
                tr!("重新检查", "重新檢查", "Check again"),
                Kind::Secondary,
            ),
            Act::Redownload => Button::new(
                "redownload",
                tr!("重新下载", "重新下載", "Redownload"),
                Kind::Primary,
            )
            .size(Size::Large),
            Act::ReconfigureClip { adjust_clip } => Button::new(
                "reconfigure-clip",
                if *adjust_clip {
                    tr!("调整裁切并重试", "調整裁切並重試", "Adjust clip & retry")
                } else {
                    tr!("重新配置并下载", "重新配置並下載", "Reconfigure & retry")
                },
                Kind::Primary,
            )
            .size(Size::Large),
            Act::Offload => Button::new(
                "offload",
                tr!("交给云离线", "交給雲離線", "Send to cloud offload"),
                Kind::Secondary,
            ),
            Act::BindCloudPlugin {
                plugin_id,
                name,
                primary,
                ..
            } => Button::new(
                SharedString::from(format!("bind-cloud-{plugin_id}")),
                tr_format!(
                    "绑定至 {name} 并继续",
                    "綁定至 {name} 並繼續",
                    "Bind to {name} & resume"
                ),
                if *primary {
                    Kind::Primary
                } else {
                    Kind::Secondary
                },
            )
            .max_w(px(320.))
            .when(*primary, |button| button.size(Size::Large)),
            Act::OpenCloudPlugins { primary } => Button::new(
                "open-cloud-plugins",
                tr!(
                    "前往插件页安装云离线插件",
                    "前往外掛頁安裝雲離線外掛",
                    "Install cloud plugin"
                ),
                if *primary {
                    Kind::Primary
                } else {
                    Kind::Secondary
                },
            )
            .when(*primary, |button| button.size(Size::Large)),
            Act::CloudPluginSignIn { plugin_id, name } => Button::new(
                SharedString::from(format!("signin-cloud-{plugin_id}")),
                tr_format!("登录 {name}", "登入 {name}", "Sign in to {name}"),
                Kind::Primary,
            )
            .max_w(px(320.))
            .size(Size::Large),
            Act::Start {
                label,
                detail,
                ready,
            } => Button::new("start", label.clone(), Kind::Primary)
                .size(Size::Large)
                .max_w(px(360.))
                .when_some(detail.clone(), |button, detail| button.detail(detail))
                .disabled(!ready),
            Act::SkipInstall => Button::new(
                "skip-install",
                tr!("不安装", "不安裝", "Skip install"),
                Kind::Secondary,
            ),
            Act::ViewPlugin { settings, .. } => Button::new(
                "view-plugin",
                if *settings {
                    tr!("打开插件设置", "開啟外掛設定", "Open plugin settings")
                } else if matches!(
                    crate::stage::offer(row),
                    Some(solen_app::Offer::AccountRequired(_))
                ) {
                    tr!("打开插件详情", "開啟外掛詳情", "Plugin details")
                } else {
                    tr!("查看", "查看", "View")
                },
                Kind::Text,
            ),
            Act::PluginLogin { .. } => Button::new(
                "plugin-stage-login",
                tr!("登录", "登入", "Sign in"),
                Kind::Primary,
            )
            .size(Size::Large),
            Act::FindPlugin => Button::new(
                "find-plugin",
                tr!("查找插件", "尋找外掛", "Find plugin"),
                Kind::Text,
            ),
            Act::BackToStreams => Button::new(
                "back-to-streams",
                tr!("返回选片", "返回選片", "Back to videos"),
                Kind::Text,
            ),
            Act::OpenPage => Button::new(
                "open-page",
                tr!("打开网页", "開啟網頁", "Open page"),
                Kind::Text,
            ),
            Act::ShowPage => Button::new(
                "show-page",
                tr!("打开网页", "開啟網頁", "Open page"),
                Kind::Primary,
            )
            .size(Size::Large),
            Act::SkipLogin => Button::new(
                "skip-login",
                tr!("不登录", "不登入", "Skip sign-in"),
                Kind::Text,
            ),
            Act::DuplicateOverwrite { allowed } => Button::new(
                "dup-overwrite",
                tr!("覆盖", "覆蓋", "Overwrite"),
                Kind::Warn,
            )
            .disabled(!allowed),
            Act::DuplicateRename => {
                Button::new("dup-rename", tr!("改名", "改名", "Rename"), Kind::Secondary)
            }
            Act::DuplicateAutoNumber(suggested) => Button::new(
                "dup-auto",
                tr!("另存为副本", "另存為副本", "Save as copy"),
                Kind::Primary,
            )
            .size(Size::Large)
            .tooltip(tr_format!(
                "另存为 {suggested}",
                "另存為 {suggested}",
                "Save as {suggested}"
            )),
            Act::ReplaceFromSourcePage { primary } => Button::new(
                "replace-from-page",
                tr!(
                    "从来源页重新取址",
                    "從來源頁重新取址",
                    "Refresh from source page"
                ),
                if *primary {
                    Kind::Primary
                } else {
                    Kind::Secondary
                },
            )
            .when(*primary, |button| button.size(Size::Large)),
            Act::ReplaceViaPlugin { name, primary } => Button::new(
                "replace-via-plugin",
                tr_format!(
                    "交给 {name} 重新解析",
                    "交給 {name} 重新解析",
                    "Re-resolve with {name}"
                ),
                if *primary {
                    Kind::Primary
                } else {
                    Kind::Secondary
                },
            )
            .max_w(px(280.))
            .when(*primary, |button| button.size(Size::Large)),
            Act::ReplaceSubmitInput => {
                let ready = !self.replace_submission(id, cx).trim().is_empty();
                Button::new(
                    "replace-submit",
                    tr!("核对并继续", "核對並繼續", "Verify & resume"),
                    Kind::Primary,
                )
                .size(Size::Large)
                .disabled(!ready)
            }
            Act::ReplaceTryAnother => Button::new(
                "replace-try-another",
                tr!("换一个地址", "換一個位址", "Try another link"),
                Kind::Secondary,
            ),
            Act::ReplaceRedownload => Button::new(
                "replace-redownload",
                tr!("重新下载 · 另存", "重新下載 · 另存", "Redownload · Save as"),
                Kind::Warn,
            )
            .size(Size::Large),
            Act::OpenDiskAccessSettings { primary } => Button::new(
                "open-disk-access-settings",
                tr!("打开系统设置", "開啟系統設定", "Open System Settings"),
                if *primary {
                    Kind::Primary
                } else {
                    Kind::Secondary
                },
            )
            .when(*primary, |button| button.size(Size::Large)),
            Act::RecheckDiskAccess { primary } => Button::new(
                "recheck-disk-access",
                tr!("重新检查并继续", "重新檢查並繼續", "Check again & continue"),
                if *primary {
                    Kind::Primary
                } else {
                    Kind::Secondary
                },
            )
            .when(*primary, |button| button.size(Size::Large)),
            Act::RelaunchForDiskAccess { primary } => Button::new(
                "relaunch-disk-access",
                tr!("重新打开 Solen", "重新開啟 Solen", "Reopen Solen"),
                if *primary {
                    Kind::Primary
                } else {
                    Kind::Secondary
                },
            )
            .when(*primary, |button| button.size(Size::Large)),
            Act::SwitchToBuiltinLogin { rank } => Button::new(
                "switch-builtin-login",
                tr!(
                    "改用内置网页登录",
                    "改用內建網頁登入",
                    "Sign in with built-in browser"
                ),
                match rank {
                    Rank::Primary => Kind::Primary,
                    Rank::Secondary => Kind::Secondary,
                    Rank::Minor => Kind::Text,
                },
            ),
            Act::DownloadWebView2 => Button::new(
                "download-webview2",
                tr!(
                    "下载 WebView2 运行时",
                    "下載 WebView2 執行階段",
                    "Download WebView2 Runtime"
                ),
                Kind::Primary,
            )
            .size(Size::Large),
        };
        button
            .on_click(cx.listener(move |this, _, window, cx| this.run(id, act.clone(), window, cx)))
            .into_any_element()
    }

    /// 做任务 `id` 舞台上的一个操作：点了按钮，或按了键（见 keys）。
    pub(super) fn run(
        &mut self,
        id: TaskId,
        act: Act,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match act {
            Act::Do(action, _) => self.perform(id, action, window, cx),
            Act::More(items) => {
                self.play_menu = None;
                self.media_process_menu = None;
                if self.more.as_ref().is_some_and(|(tid, _)| *tid == id) {
                    self.more = None;
                } else {
                    self.more = Some((id, items));
                }
            }
            Act::MediaProcess => {
                let target_path = self.tasks.read(cx).row(id).and_then(|row| {
                    row.present
                        .as_ref()
                        .and_then(|p| p.playable_path.clone().or_else(|| p.shown.clone()))
                        .or_else(|| main_output(&row.task.spec).map(std::path::Path::to_path_buf))
                });
                self.open_toolbox_for_task(Some(id), target_path, window, cx);
            }
            Act::RetryDirectProxy => {
                self.more = None;
                self.retry_direct_proxy(id, cx);
            }
            Act::RecheckOutput => self
                .tasks
                .update(cx, |tasks, cx| tasks.check_output(id, None, cx)),
            Act::LocateOutput => self.locate_output(id, cx),
            Act::Redownload => self.redownload_task(id, window, cx),
            Act::ReconfigureClip { adjust_clip } => {
                self.reconfigure_clip_task(id, adjust_clip, window, cx)
            }
            Act::Offload => self.tasks.update(cx, |tasks, cx| tasks.offload(id, cx)),
            Act::BindCloudPlugin {
                plugin_id,
                account_id,
                ..
            } => {
                self.tasks.update(cx, |tasks, cx| {
                    tasks.bind_cloud_plugin_and_resume(id, &plugin_id, account_id.as_deref(), cx);
                });
            }
            Act::OpenCloudPlugins { .. } => self.open_plugins(None, window, cx),
            Act::CloudPluginSignIn { plugin_id, .. } => {
                self.open_plugins_at(plugin_id, false, window, cx);
            }
            Act::Start { .. } => self.request_start(id, window, cx),
            Act::SkipInstall => self.tasks.update(cx, |tasks, cx| {
                // 没成时原因已提示
                let _chosen = tasks.choose(id, Answer::SkipInstall, cx);
            }),
            Act::ViewPlugin {
                id: plugin_id,
                settings,
            } => self.open_plugins_at(plugin_id, settings, window, cx),
            Act::PluginLogin { plugin } => self.open_stage_plugin_login(plugin, window, cx),
            Act::OpenPage | Act::FindPlugin | Act::BackToStreams => {
                if self
                    .outputs
                    .get(&id)
                    .is_some_and(|d| d.name.is_some() && !d.ready())
                {
                    self.tell(
                        tr!(
                            "请先核对文件名和保存目录",
                            "請先核對檔名和儲存目錄",
                            "Check the file name and folder first."
                        )
                        .to_owned(),
                        cx,
                    );
                    return;
                }
                self.remember_video(id, cx);
                let answer = match act {
                    Act::OpenPage => Answer::OpenPage,
                    Act::FindPlugin => Answer::FindPlugin,
                    _ => Answer::BackToStreams,
                };
                self.tasks.update(cx, |tasks, cx| {
                    let _chosen = tasks.choose(id, answer, cx);
                });
            }
            Act::ShowPage => self.folded = None,
            Act::SkipLogin => self.tasks.update(cx, |tasks, cx| {
                // 没成时原因已提示
                let _chosen = tasks.choose(id, Answer::SkipLogin, cx);
            }),
            Act::DuplicateAutoNumber(_) => self.tasks.update(cx, |tasks, cx| {
                let _chosen = tasks.choose(
                    id,
                    Answer::Duplicate(solen_app::DuplicateChoice::AutoNumber),
                    cx,
                );
            }),
            Act::DuplicateOverwrite { allowed } if allowed => self.tasks.update(cx, |tasks, cx| {
                let _chosen = tasks.choose(
                    id,
                    Answer::Duplicate(solen_app::DuplicateChoice::Overwrite),
                    cx,
                );
            }),
            Act::DuplicateOverwrite { .. } => {}
            Act::DuplicateRename => self.submit_duplicate_rename(id, cx),
            Act::ReplaceFromSourcePage { .. } => self.replace_source_with(
                id,
                solen_app::ReplaceInput::FromSourcePage,
                false,
                window,
                cx,
            ),
            Act::ReplaceViaPlugin { .. } => self.replace_source_with(
                id,
                solen_app::ReplaceInput::ReResolvePlugin,
                false,
                window,
                cx,
            ),
            Act::ReplaceSubmitInput => self.submit_replace_input(id, window, cx),
            Act::ReplaceTryAnother => self.try_another_replace_link(id, window, cx),
            Act::ReplaceRedownload => self.redownload_unconfirmed(id, window, cx),
            Act::OpenDiskAccessSettings { .. } => {
                self.more = None;
                crate::disk_access::DiskAccessGuide::open_for_task(id, cx);
            }
            Act::RecheckDiskAccess { .. } => {
                self.more = None;
                crate::disk_access::DiskAccessGuide::recheck_task(id, cx);
            }
            Act::RelaunchForDiskAccess { .. } => {
                self.more = None;
                crate::disk_access::DiskAccessGuide::relaunch_for_task(id, cx);
            }
            Act::SwitchToBuiltinLogin { .. } => {
                self.more = None;
                crate::disk_access::DiskAccessGuide::switch_task_to_login(id, cx);
            }
            Act::DownloadWebView2 => {
                self.more = None;
                cx.open_url(solen_webview::WEBVIEW2_DOWNLOAD_URL);
            }
        }
        cx.notify();
    }

    /// 「更多」触发按钮（菜单本身统一挂载于窗口根浮层自动向上翻转展开，杜绝容器裁切）。
    fn more(&self, row: &Row, items: Vec<MoreItem>, cx: &Context<Self>) -> AnyElement {
        let id = row.task.id;
        let toggle = Act::More(items);
        div()
            .relative()
            .child(
                Button::new("more", tr!("更多", "更多", "More"), Kind::Text).on_click(
                    cx.listener(move |this, _, window, cx| {
                        this.run(id, toggle.clone(), window, cx)
                    }),
                ),
            )
            .child(crate::widgets::anchor_probe(
                &self.anchors,
                "stage-more-btn",
            ))
            .into_any_element()
    }

    /// 渲染挂载在窗口根浮层的「更多」菜单卡片。
    pub(super) fn render_more_floating_menu(
        &self,
        id: TaskId,
        items: Vec<MoreItem>,
        placement: crate::widgets::DropdownPlacement,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let tasks = self.tasks.read(cx);
        let row = tasks.row(id)?;
        let menu_items = items.into_iter().map(|item| match item {
            MoreItem::Action(action) => self
                .action(row, action, Rank::Minor, cx)
                .w_full()
                .justify_start()
                .into_any_element(),
            MoreItem::Redownload => Button::new(
                "more-redownload",
                tr!("重新下载", "重新下載", "Redownload"),
                Kind::Text,
            )
            .w_full()
            .justify_start()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.more = None;
                this.redownload_task(id, window, cx);
            }))
            .into_any_element(),
            MoreItem::CopyDownloadLink => Button::new(
                "more-copy-download-link",
                tr!("复制下载链接", "複製下載連結", "Copy download link"),
                Kind::Text,
            )
            .w_full()
            .justify_start()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.more = None;
                this.copy_task_download_link(id, cx);
                cx.notify();
            }))
            .into_any_element(),
            MoreItem::CopySourcePageLink => Button::new(
                "more-copy-source-page-link",
                tr!("复制来源页链接", "複製來源頁連結", "Copy source page link"),
                Kind::Text,
            )
            .w_full()
            .justify_start()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.more = None;
                this.copy_task_source_page_link(id, cx);
                cx.notify();
            }))
            .into_any_element(),
            MoreItem::FindPlugin => Button::new(
                "more-find-plugin",
                tr!("查找插件", "尋找外掛", "Find plugin"),
                Kind::Text,
            )
            .w_full()
            .justify_start()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.more = None;
                this.run(id, Act::FindPlugin, window, cx);
            }))
            .into_any_element(),
            MoreItem::EditTaskProxy => Button::new(
                "more-task-proxy",
                tr!("任务代理…", "任務代理…", "Task proxy…"),
                Kind::Text,
            )
            .w_full()
            .justify_start()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_task_proxy_panel(id, window, cx);
            }))
            .into_any_element(),
            MoreItem::LocateOutput => Button::new(
                "more-locate-output",
                tr!("定位文件…", "定位檔案…", "Locate file…"),
                Kind::Text,
            )
            .w_full()
            .justify_start()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.more = None;
                this.run(id, Act::LocateOutput, window, cx);
            }))
            .into_any_element(),
            MoreItem::RecheckOutput => Button::new(
                "more-recheck-output",
                tr!(
                    "重新检查原位置",
                    "重新檢查原位置",
                    "Check original location"
                ),
                Kind::Text,
            )
            .w_full()
            .justify_start()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.more = None;
                this.run(id, Act::RecheckOutput, window, cx);
            }))
            .into_any_element(),
            MoreItem::ViewPlugin {
                id: plugin_id,
                settings,
            } => Button::new(
                "more-plugin-settings",
                if settings {
                    tr!("打开插件设置", "開啟外掛設定", "Plugin settings")
                } else {
                    tr!("查看插件详情", "查看外掛詳情", "Plugin details")
                },
                Kind::Text,
            )
            .w_full()
            .justify_start()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.more = None;
                this.open_plugins_at(plugin_id.clone(), settings, window, cx);
            }))
            .into_any_element(),
            MoreItem::OpenDiskAccessSettings => Button::new(
                "more-open-disk-access",
                tr!("打开系统设置", "開啟系統設定", "Open System Settings"),
                Kind::Text,
            )
            .w_full()
            .justify_start()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.run(
                    id,
                    Act::OpenDiskAccessSettings { primary: false },
                    window,
                    cx,
                );
            }))
            .into_any_element(),
            MoreItem::SwitchToBuiltinLogin => Button::new(
                "more-builtin-login",
                tr!(
                    "改用内置网页登录",
                    "改用內建網頁登入",
                    "Sign in with built-in browser"
                ),
                Kind::Text,
            )
            .w_full()
            .justify_start()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.run(
                    id,
                    Act::SwitchToBuiltinLogin { rank: Rank::Minor },
                    window,
                    cx,
                );
            }))
            .into_any_element(),
            MoreItem::ScheduleStart => {
                let scheduled = row.task.scheduled_at.is_some();
                Button::new(
                    "more-schedule-start",
                    if scheduled {
                        tr!("取消定时开始", "取消定時開始", "Cancel scheduled start")
                    } else {
                        tr!(
                            "定时 1 小时后开始",
                            "定時 1 小時後開始",
                            "Schedule start in 1 hour"
                        )
                    },
                    Kind::Text,
                )
                .w_full()
                .justify_start()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.more = None;
                    let target = if scheduled {
                        None
                    } else {
                        Some(crate::clock::unix_now() + 3600)
                    };
                    if let Err(err) = this
                        .tasks
                        .update(cx, |tasks, cx| tasks.set_task_schedule(id, target, cx))
                    {
                        this.tell(err, cx);
                    }
                }))
                .into_any_element()
            }
        });
        let inner_max_h = (placement.max_height - 14.0).max(96.0);
        Some(
            crate::widgets::apply_dropdown_placement(
                div()
                    .id("more-actions")
                    .occlude()
                    .p(px(6.))
                    .rounded(px(CONTAINER_RADIUS))
                    .bg(theme::bg())
                    .border_1()
                    .border_color(theme::outline())
                    .shadow_lg()
                    .child(
                        div()
                            .w_full()
                            .max_h(px(inner_max_h))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(menu_items)
                            .overflow_y_scrollbar()
                            .id("more-actions-scroll"),
                    ),
                placement,
            )
            .into_any_element(),
        )
    }

    /// 服务排定的一个操作（[`solen_app::plan`]）。
    fn action(&self, row: &Row, action: Action, rank: Rank, cx: &Context<Self>) -> Button {
        let id = row.task.id;
        let failed = matches!(row.task.status, Status::Failed(_));
        let recorded = || {
            // 不知道已录多久（任务目录读不出、还没报进度）时不写
            Amount::of(row).map(|amount| {
                tr_format!(
                    "已录 {}",
                    "已錄 {}",
                    "Recorded {}",
                    format::clock(amount.duration)
                )
            })
        };
        let mut detail = None;
        let mut kind = match rank {
            Rank::Primary if failed => Kind::Warn,
            Rank::Primary => Kind::Primary,
            Rank::Secondary => Kind::Secondary,
            Rank::Minor => Kind::Text,
        };
        let confirming = needs_confirm(row) && self.confirm_discard == Some(id);
        let (key, label): (&'static str, SharedString) = match action {
            Action::PasteCurl => (
                "paste-curl",
                tr!(
                    "粘贴 curl 并重试",
                    "貼上 curl 並重試",
                    "Paste cURL and retry"
                )
                .into(),
            ),
            Action::EditHeaders if row.task.spec.headers.is_empty() => (
                "headers",
                tr!("添加请求头", "新增請求標頭", "Add headers").into(),
            ),
            Action::EditHeaders => (
                "headers",
                tr!("修改请求头", "修改請求標頭", "Edit headers").into(),
            ),
            Action::WriteRecorded => {
                detail = recorded();
                (
                    "write-recorded",
                    tr!("写出已录的内容", "輸出已錄的內容", "Save recording").into(),
                )
            }
            Action::SwitchToHls => (
                "switch-hls",
                tr!("改存本地 HLS", "改存本地 HLS", "Use local HLS").into(),
            ),
            Action::SwitchToMatroska => {
                let audio_only = row.task.spec.web().is_some_and(|web| web.video.is_none())
                    || row.task.spec.hls().is_some_and(|hls| hls.audio_only);
                if audio_only {
                    ("switch-mkv", tr!("改用 MKA", "改用 MKA", "Use MKA").into())
                } else {
                    ("switch-mkv", tr!("改用 MKV", "改用 MKV", "Use MKV").into())
                }
            }
            Action::InstallPlugin => ("install-plugin", self.install_plugin_label(row, cx)),
            Action::Resume if matches!(row.task.status, Status::Waiting(_)) => {
                ("resume", tr!("重新检测", "重新檢測", "Check again").into())
            }
            Action::Resume => ("resume", resume_label(failed, row.task.write_only).into()),
            Action::OpenFolder => (
                "open-folder",
                tr!("打开保存目录", "開啟儲存目錄", "Open folder").into(),
            ),
            Action::LogIn => (
                "log-in",
                tr!(
                    "登录云离线插件",
                    "登入雲離線外掛",
                    "Sign in to cloud plugin"
                )
                .into(),
            ),
            Action::OpenPage => (
                "open-login",
                tr!("在网页中登录", "在網頁中登入", "Sign in on page").into(),
            ),
            Action::LocalTorrent => (
                "local-torrent",
                tr!("改用本机 BT", "改用本機 BT", "Use local BT").into(),
            ),
            Action::Pause if row.logging_in() => (
                "pause",
                tr!("取消登录", "取消登入", "Cancel sign-in").into(),
            ),
            Action::Pause => ("pause", tr!("暂停", "暫停", "Pause").into()),
            Action::StartNow => ("start-now", tr!("立即开始", "立即開始", "Start now").into()),
            Action::MoveToFront => (
                "move-to-front",
                tr!("移到最前", "移到最前", "Move to front").into(),
            ),
            Action::OpenSourcePage => (
                "open-source-page",
                tr!("打开来源页", "開啟來源頁", "Open source page").into(),
            ),
            Action::RequestExtensionCookies => (
                "request-extension-cookies",
                tr!(
                    "从浏览器扩展获取登录",
                    "從瀏覽器擴充功能取得登入",
                    "Sign in via browser extension"
                )
                .into(),
            ),
            Action::Stop => {
                let has_segments = Amount::of(row).is_some_and(|amount| amount.done > 0);
                detail = if has_segments {
                    recorded()
                } else {
                    Some(tr!("尚未录到分片", "尚未錄到分片", "No segments yet").to_owned())
                };
                (
                    "stop",
                    tr!("停止并写出", "停止並輸出", "Stop and save").into(),
                )
            }
            Action::Discard if confirming => {
                kind = Kind::Warn;
                (
                    "discard",
                    tr!(
                        "再次点击以删除已下载的内容",
                        "再次按一下以刪除已下載的內容",
                        "Click again to delete downloaded data"
                    )
                    .into(),
                )
            }
            Action::Discard if row.task.status == Status::DiscardUnfinished => (
                "discard",
                tr!("再次放弃", "再次放棄", "Retry discard").into(),
            ),
            Action::Discard => ("discard", tr!("放弃任务", "放棄任務", "Discard").into()),
            Action::Forget => (
                "forget",
                tr!("从列表移除", "從清單移除", "Remove from list").into(),
            ),
            Action::DeleteFiles if self.confirm_discard == Some(id) => {
                kind = Kind::Warn;
                (
                    "delete-files",
                    tr!(
                        "再次点击以删除文件与记录",
                        "再次按一下以刪除檔案與紀錄",
                        "Click again to delete files and record"
                    )
                    .into(),
                )
            }
            Action::DeleteFiles => (
                "delete-files",
                tr!("连同文件一起删除", "連同檔案一起刪除", "Delete with files").into(),
            ),
            Action::Seed => ("seed", tr!("做种", "做種", "Seed").into()),
            Action::StopSeeding => (
                "stop-seeding",
                tr!("停止做种", "停止做種", "Stop seeding").into(),
            ),
            Action::Play => ("play", tr!("播放", "播放", "Play").into()),
            Action::Open => ("open", tr!("打开", "開啟", "Open").into()),
            Action::Reveal => ("reveal", reveal().into()),
        };
        let destructive = matches!(action, Action::DeleteFiles)
            || (action == Action::Discard
                && !confirming
                && row.task.status != Status::DiscardUnfinished);
        let stop_disabled =
            action == Action::Stop && Amount::of(row).is_none_or(|amount| amount.done == 0);
        let button = Button::new(key, label, kind)
            .when(rank == Rank::Primary, |button| button.size(Size::Large))
            .when_some(detail, |button, detail| button.detail(detail))
            .when(action == Action::Stop, |button| button.fill(theme::live()))
            .disabled(stop_disabled)
            .when(destructive && kind == Kind::Text, |button| {
                button.text_color(theme::alpha(theme::danger(), 0.88))
            });
        button
            .on_click(cx.listener(move |this, _, window, cx| this.perform(id, action, window, cx)))
    }

    /// 对任务 `id` 做服务排定的一个操作；它已不在了时什么也不做。
    fn perform(&mut self, id: TaskId, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        self.more = None;
        self.play_menu = None;
        cx.notify();
        let Some(row) = self.tasks.read(cx).row(id) else {
            return;
        };
        let spec = &row.task.spec;
        match action {
            Action::PasteCurl => self.paste_curl(id, window, cx),
            Action::EditHeaders => self.edit_headers(id, window, cx),
            Action::WriteRecorded => self.write_recorded(id, cx),
            Action::SwitchToHls => self.switch_to_hls(id, cx),
            Action::SwitchToMatroska => self.switch_to_matroska(id, cx),
            Action::InstallPlugin => self.install_task_plugin(id, cx),
            Action::Resume => self.resume(id, cx),
            Action::OpenFolder => cx.open_with_system(&folder(spec)),
            Action::LogIn => self.log_in_cloud_plugin(id, window, cx),
            Action::OpenPage => self.tasks.update(cx, |tasks, cx| tasks.open_page(id, cx)),
            Action::LocalTorrent => self.submit(spec.url.to_string(), window, cx),
            Action::Pause => self.pause_group(vec![id], window, cx),
            Action::StartNow => self.tasks.update(cx, |tasks, cx| tasks.start_now(id, cx)),
            Action::MoveToFront => self
                .tasks
                .update(cx, |tasks, cx| tasks.move_to_front(id, cx)),
            Action::OpenSourcePage => {
                if let Some(url) = spec.openable_source_page() {
                    cx.open_url(url.as_str());
                }
            }
            Action::RequestExtensionCookies => {
                self.tasks
                    .update(cx, |tasks, cx| tasks.request_extension_cookies(id, cx));
            }
            Action::Stop => self.tasks.read(cx).stop(id),
            Action::Discard => {
                let confirmed = !needs_confirm(row) || self.confirm_discard == Some(id);
                self.discard(id, confirmed, cx);
            }
            Action::Forget => self.tasks.update(cx, |tasks, cx| tasks.forget(id, cx)),
            Action::DeleteFiles => {
                let confirmed = self.confirm_discard == Some(id);
                self.delete_files(id, confirmed, cx);
            }
            Action::Seed => self.tasks.update(cx, |tasks, cx| tasks.seed(id, cx)),
            Action::StopSeeding => self
                .tasks
                .update(cx, |tasks, cx| tasks.stop_seeding(id, cx)),
            Action::Play => {
                self.play_task_default(id, true, cx);
            }
            Action::Open => {
                let shown = row
                    .present
                    .as_ref()
                    .filter(|present| present.openable)
                    .and_then(|present| present.shown.clone());
                if let Some(path) = shown {
                    if path.is_file() {
                        cx.open_with_system(&path);
                    } else {
                        self.tell(
                            tr!(
                                "文件已不在原处，无法打开。",
                                "檔案已不在原處，無法開啟。",
                                "File not found. Cannot open."
                            )
                            .to_owned(),
                            cx,
                        );
                    }
                }
            }
            Action::Reveal => {
                let shown = row
                    .present
                    .as_ref()
                    .and_then(|present| present.shown.clone());
                let path = shown.unwrap_or_else(|| {
                    main_output(spec).expect("完成的任务都有输出").to_path_buf()
                });
                cx.reveal_path(&path);
            }
        }
    }

    pub(super) fn copy_task_download_link(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let link = self
            .tasks
            .read(cx)
            .row(id)
            .and_then(|row| row.task.spec.copyable_download_url());
        let Some(link) = link else {
            return;
        };
        crate::clipboard::write_text(link, cx);
        self.tell(
            tr!("已复制下载链接", "已複製下載連結", "Download link copied").to_owned(),
            cx,
        );
    }

    pub(super) fn copy_task_source_page_link(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let link = self
            .tasks
            .read(cx)
            .row(id)
            .and_then(|row| row.task.spec.copyable_source_page_url());
        let Some(link) = link else {
            return;
        };
        crate::clipboard::write_text(link, cx);
        self.tell(
            tr!(
                "已复制来源页链接",
                "已複製來源頁連結",
                "Source page link copied"
            )
            .to_owned(),
            cx,
        );
    }

    pub(super) fn play_media_file(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        if !path.exists() {
            self.tell(
                tr!(
                    "文件已不在原处，无法播放。",
                    "檔案已不在原處，無法播放。",
                    "File not found. Cannot play."
                )
                .to_owned(),
                cx,
            );
            return;
        }
        #[cfg(target_os = "windows")]
        {
            cx.open_with_system(&path);
        }
        #[cfg(not(target_os = "windows"))]
        {
            let task = cx
                .background_executor()
                .spawn(async move { launch_media_file_unix(&path) });
            cx.spawn(async move |this, cx| {
                let result = task.await;
                if let Err(detail) = result {
                    let reveal_name = reveal();
                    let message = if detail.is_empty() {
                        tr_format!(
                            "未找到可用的默认视频播放器或打开失败，可点击「{reveal_name}」查看文件。",
                            "找不到可用的預設影片播放器或開啟失敗，可點擊「{reveal_name}」查看檔案。",
                            "No default video player found or failed to open. Use “{reveal_name}” to view the file."
                        )
                    } else {
                        tr_format!(
                            "未找到可用的默认视频播放器或打开失败（{detail}），可点击「{reveal_name}」查看文件。",
                            "找不到可用的預設影片播放器或開啟失敗（{detail}），可點擊「{reveal_name}」查看檔案。",
                            "Could not open a video player ({detail}). Use “{reveal_name}” to view the file."
                        )
                    };
                    let _closed = this.update(cx, |this, cx| {
                        this.tell(message, cx);
                    });
                }
            })
            .detach();
        }
    }

    fn locate_output(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr!("定位文件", "定位檔案", "Locate file").into()),
        });
        cx.spawn(async move |this, cx| {
            let selected = picked.await;
            let _closed = this.update(cx, |this, cx| match selected {
                Ok(Ok(Some(mut paths))) if !paths.is_empty() => {
                    this.tasks.update(cx, |tasks, cx| {
                        tasks.check_output(id, Some(paths.swap_remove(0)), cx)
                    })
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => this.tell(
                    tr_format!(
                        "无法选择文件 · {e}",
                        "無法選擇檔案 · {e}",
                        "Cannot choose file · {e}"
                    ),
                    cx,
                ),
                Err(_) => this.tell(
                    tr!(
                        "文件选择没有返回结果",
                        "檔案選擇沒有回傳結果",
                        "The file picker did not respond"
                    )
                    .to_owned(),
                    cx,
                ),
            });
        })
        .detach();
    }

    fn install_plugin_label(&self, row: &Row, cx: &Context<Self>) -> SharedString {
        let Some(web) = row.task.spec.web() else {
            return tr!(
                "安装插件并重试",
                "安裝外掛並重試",
                "Install plugin and retry"
            )
            .into();
        };
        let found = self
            .tasks
            .read(cx)
            .service()
            .plugins()
            .into_iter()
            .find(|info| info.id == web.plugin);
        match found {
            Some(info) if matches!(info.state, PluginState::Broken(_)) => tr_format!(
                "重新安装 {} 并重试",
                "重新安裝 {} 並重試",
                "Reinstall {} and retry",
                crate::i18n::plugin(&info.name, &info.name_i18n)
            )
            .into(),
            Some(info) => tr_format!(
                "安装 {} 并重试",
                "安裝 {} 並重試",
                "Install {} and retry",
                crate::i18n::plugin(&info.name, &info.name_i18n)
            )
            .into(),
            None => tr_format!(
                "安装 {} 并重试",
                "安裝 {} 並重試",
                "Install {} and retry",
                web.plugin
            )
            .into(),
        }
    }
}

/// 放弃任务 `row` 要不要再确认一次：没定下的任务没有本机数据，不用。
fn needs_confirm(row: &Row) -> bool {
    row.task.spec.pending().is_none()
}
