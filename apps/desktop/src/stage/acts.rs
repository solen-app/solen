//! 操作一行里的操作：服务排定的（[`solen_app::plan`]）按先后分成主、次与「更多」，最左是放弃或从列表移除；等用户的
//! 舞台自己列出。

use solen_app::{Action, DoneTarget, FailureKind, Situation, Status, plan};

use super::Around;
use crate::tasks::{Row, main_output};

/// 「更多」弹出菜单里的一项操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoreItem {
    Action(Action),
    Redownload,
    CopyDownloadLink,
    CopySourcePageLink,
    FindPlugin,
    EditTaskProxy,
    LocateOutput,
    RecheckOutput,
    ViewPlugin { id: String, settings: bool },
    OpenDiskAccessSettings,
    SwitchToBuiltinLogin,
    ScheduleStart,
}

/// 舞台上的一个操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Do(Action, Rank),
    RecheckOutput,
    LocateOutput,
    /// 已完成但文件不在原处时在底栏直接提供的「重新下载」主操作
    Redownload,
    /// 点播裁切越界、直播误设裁切或分片计划变更时：重新探测并停在统一选轨舞台调整参数
    ReconfigureClip {
        adjust_clip: bool,
    },
    /// 403 且生效代理非直连时：切换此任务为直连并立即重试
    RetryDirectProxy,
    /// 放不下的其余操作，点开后在按钮上方列出
    More(Vec<MoreItem>),
    /// 把还没定下的磁力 / eD2k / 种子任务交给已就绪的云离线插件
    Offload,
    /// 将未绑定或登录失效的云离线任务（含历史内置 PikPak 迁出旧任务）绑定至指定云离线插件并立即继续
    BindCloudPlugin {
        plugin_id: String,
        account_id: Option<String>,
        name: String,
        primary: bool,
    },
    /// 无可用云离线插件时：打开插件页引导安装云离线插件
    OpenCloudPlugins {
        primary: bool,
    },
    /// 云离线插件尚未登录有效账号时：打开插件管理定位到该插件完成账号登录
    CloudPluginSignIn {
        plugin_id: String,
        name: String,
    },
    /// 照舞台上的选择开始（主操作）：`label` 写在按钮上，`detail` 为按钮上的小字；`ready` 为 false 时不可用
    Start {
        label: String,
        detail: Option<String>,
        ready: bool,
    },
    /// 不安装插件，改到网页里找流
    SkipInstall,
    /// 打开插件页查看对应插件的详情（`settings` 为 true 时聚焦到设置区）
    ViewPlugin {
        id: String,
        settings: bool,
    },
    /// 在任务舞台内打开协议 2 插件的原生登录会话（稿 `L4`）
    PluginLogin {
        plugin: String,
    },
    /// 从选流打开网页，由用户在里面找
    OpenPage,
    FindPlugin,
    BackToStreams,
    /// 再打开用户收起了的网页
    ShowPage,
    /// 不在登录用的网页里登录了：关掉网页
    SkipLogin,
    /// 重名询问：自动编号另存为推荐名
    DuplicateAutoNumber(String),
    /// 重名询问：覆盖已有文件（仅当无进行中任务占用该路径时可用）
    DuplicateOverwrite {
        allowed: bool,
    },
    /// 重名询问：用输入框里的新文件名保存
    DuplicateRename,
    /// 换源：从来源页重新取址
    ReplaceFromSourcePage {
        primary: bool,
    },
    /// 换源：交给认领插件重新解析
    ReplaceViaPlugin {
        name: String,
        primary: bool,
    },
    /// 换源：核对换源输入框中的新链接或 cURL 命令
    ReplaceSubmitInput,
    /// 核对未通过：另存为新文件重新下载（警告样式，保留原任务已下部分）
    ReplaceRedownload,
    /// 核对未通过：清除未确认记录，换一个地址重试
    ReplaceTryAnother,
    /// macOS 完全磁盘访问权限失败页（稿 D3）：打开系统设置并显示原生悬浮窗
    OpenDiskAccessSettings {
        primary: bool,
    },
    /// macOS 完全磁盘访问权限失败页（稿 D3）：按原任务重新检查并继续
    RecheckDiskAccess {
        primary: bool,
    },
    /// macOS 完全磁盘访问权限失败页（稿 D3）：重新打开 Solen 并在重开后自动重试一次
    RelaunchForDiskAccess {
        primary: bool,
    },
    /// macOS 完全磁盘访问权限失败页（稿 D3）：改用内置网页登录
    SwitchToBuiltinLogin {
        rank: Rank,
    },
    /// Windows 缺少 Edge WebView2 运行时：打开微软官方常青版安装器下载页
    DownloadWebView2,
    /// 已完成音视频任务底栏拆分按钮 `[媒体处理 | ▾]`（左侧进工作台时间线，右侧一键套用预设）
    MediaProcess,
}

/// 一个操作画得多重。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rank {
    Primary,
    Secondary,
    Minor,
}

/// 放弃任务。
pub(super) const DISCARD: Act = Act::Do(Action::Discard, Rank::Minor);

/// 向已有操作栏的「更多」菜单追加一项；若当前尚无「更多」，则在首个非放弃项处插入。
pub(super) fn push_more(acts: &mut Vec<Act>, item: MoreItem) {
    if let Some(Act::More(items)) = acts.iter_mut().find(|a| matches!(a, Act::More(_))) {
        if !items.contains(&item) {
            items.push(item);
        }
        return;
    }
    let insert_at = acts
        .iter()
        .position(|a| {
            matches!(
                a,
                Act::Do(Action::Discard | Action::Forget | Action::DeleteFiles, _) | Act::SkipLogin
            )
        })
        .map_or(0, |pos| pos + 1);
    acts.insert(insert_at, Act::More(vec![item]));
}

/// 服务给任务 `row` 排定的操作，从左到右。
pub(super) fn planned(row: &Row, around: &Around<'_>) -> Vec<Act> {
    let done_target = match &row.present {
        Some(present) if present.playable => DoneTarget::Playable,
        Some(present) if present.openable => DoneTarget::SingleFile {
            risky: present.open_risky,
        },
        Some(_) => DoneTarget::Directory,
        None => DoneTarget::Auto,
    };
    let mut actions = plan(
        &row.task,
        Situation {
            recording: row.recording(),
            offered: false,
            logging_in: row.logging_in(),
            // 应用启动时即注册了网页宿主
            pages: true,
            plugin_installable: around.plugin_installable,
            site_cookie_extension: around.site_cookie_extension,
            done_target,
        },
    )
    .actions;
    if row.task.status == Status::Done {
        if row
            .present
            .as_ref()
            .is_none_or(|p| p.shown.is_none() && !p.has_sidecars)
        {
            actions.retain(|action| *action != Action::DeleteFiles);
        }
        if let Some(present) = &row.present {
            actions.retain(|action| match action {
                Action::Play => present.playable,
                Action::Open => present.openable,
                Action::Reveal | Action::Seed => present.shown.is_some(),
                _ => true,
            });
        }
    }
    let last = actions
        .pop()
        .expect("放弃或从列表移除总在最后：只有正在放弃的任务没有操作，它的状态不在这里");
    if row.task.status == Status::Done && row.present.as_ref().is_none_or(|p| p.shown.is_none()) {
        let mut acts = vec![Act::Do(last, Rank::Minor)];
        acts.extend(
            actions
                .into_iter()
                .filter(|a| {
                    matches!(
                        a,
                        Action::Forget | Action::OpenSourcePage | Action::StopSeeding
                    )
                })
                .map(|a| {
                    let rank = if a == Action::Forget {
                        Rank::Minor
                    } else {
                        Rank::Secondary
                    };
                    Act::Do(a, rank)
                }),
        );
        if row.present.is_some() {
            if matches!(
                &row.task.spec.kind,
                solen_app::Kind::File(_) | solen_app::Kind::Web(_)
            ) || row
                .task
                .spec
                .hls()
                .is_some_and(|hls| hls.output.options().target.file().is_some())
            {
                acts.push(Act::LocateOutput);
            }
            acts.push(Act::RecheckOutput);
            if row.task.can_redownload() {
                acts.push(Act::Redownload);
            }
        }
        return acts;
    }
    let can_proxy =
        row.idle() && !row.logging_in() && row.task.can_set_proxy() && !around.plugin_multiplex;
    let headers_front = matches!(
        &row.task.status,
        Status::Failed(f) if f.kind.headers_likely_missing()
    );
    let mut deferred_more = Vec::new();
    if !headers_front && let Some(pos) = actions.iter().position(|a| *a == Action::EditHeaders) {
        actions.remove(pos);
        deferred_more.push(MoreItem::Action(Action::EditHeaders));
    }
    let offer_direct_retry = can_proxy
        && !around.effective_proxy_direct
        && matches!(&row.task.status, Status::Failed(f) if f.kind == FailureKind::Status(403));

    let webview2_missing = matches!(
        &row.task.status,
        Status::Failed(failure) if super::stopped::is_webview2_missing(failure)
    );
    let clip_reconfigure = match &row.task.status {
        Status::Failed(failure) if row.task.can_redownload() => {
            super::stopped::clip_failure_guidance(failure).map(|(_, _, _, adjust)| adjust)
        }
        _ => None,
    };

    // 云离线任务（含历史内置 PikPak 迁出后未绑定插件的未完成旧任务，或云离线账号/插件需重新绑定的失败任务）：
    // 已下载完成的任务（Status::Done）及放弃未完成（Status::DiscardUnfinished）直接走下方通用成品/清理操作栏；
    // 未完成且缺绑定时才在底部舞台操作栏给出「绑定至 <插件名> 并继续」「登录 <插件名>」或「前往插件页安装云离线插件」入口
    if let solen_app::Kind::Cloud(cloud) = &row.task.spec.kind {
        let needs_cloud_bind = !matches!(row.task.status, Status::Done | Status::DiscardUnfinished)
            && (cloud.plugin.is_none()
                || matches!(
                    &row.task.status,
                    Status::Failed(f) if matches!(f.kind, FailureKind::CloudLogin | FailureKind::Plugin)
                ));
        if needs_cloud_bind {
            let scheme = match row.task.spec.url.scheme() {
                "ed2k" => solen_app::plugin::CloudScheme::Ed2k,
                "file" => solen_app::plugin::CloudScheme::Torrent,
                _ => solen_app::plugin::CloudScheme::Magnet,
            };
            let matching: Vec<&solen_app::CloudPluginOption> = around
                .cloud_plugins
                .iter()
                .filter(|opt| opt.schemes.contains(&scheme))
                .collect();
            let ready_opts: Vec<&solen_app::CloudPluginOption> =
                matching.iter().copied().filter(|opt| opt.ready).collect();
            let mut acts = vec![Act::Do(last, Rank::Minor)];
            if row.task.spec.url.scheme() == "magnet" {
                acts.push(Act::Do(Action::LocalTorrent, Rank::Secondary));
            }
            if !ready_opts.is_empty() {
                for (idx, opt) in ready_opts.iter().rev().enumerate() {
                    let is_primary = idx + 1 == ready_opts.len();
                    acts.push(Act::BindCloudPlugin {
                        plugin_id: opt.plugin_id.clone(),
                        account_id: opt.account_id.clone(),
                        name: opt.name.clone(),
                        primary: is_primary,
                    });
                }
                return acts;
            }
            if let Some(unlogged) = matching.first() {
                if unlogged.requires_account {
                    acts.push(Act::CloudPluginSignIn {
                        plugin_id: unlogged.plugin_id.clone(),
                        name: unlogged.name.clone(),
                    });
                } else {
                    acts.push(Act::ViewPlugin {
                        id: unlogged.plugin_id.clone(),
                        settings: true,
                    });
                }
                return acts;
            }
            acts.push(Act::OpenCloudPlugins { primary: true });
            return acts;
        }
    }
    if actions.is_empty() {
        let mut acts = vec![Act::Do(
            last,
            if webview2_missing || clip_reconfigure.is_some() {
                Rank::Minor
            } else {
                Rank::Primary
            },
        )];
        for item in deferred_more {
            push_more(&mut acts, item);
        }
        if can_proxy {
            push_more(&mut acts, MoreItem::EditTaskProxy);
        }
        if let Some(adjust_clip) = clip_reconfigure {
            acts.push(Act::ReconfigureClip { adjust_clip });
        } else if webview2_missing {
            acts.push(Act::DownloadWebView2);
        }
        return acts;
    }
    let mut rest = actions.into_iter();
    let first = rest.next();
    let second = rest.next();
    let mut more: Vec<MoreItem> = rest.map(MoreItem::Action).collect();
    more.extend(deferred_more);

    // 完成页输出路径与原主输出不一致时，将「定位文件」「重新检查原位置」收归底栏「更多」
    if row.task.status == Status::Done
        && let Some(at) = &row.present
        && let Some(path) = at.shown.as_deref()
        && Some(path) != main_output(&row.task.spec)
    {
        // 主文件不在而回退到本地 HLS 目录时（`playable_path` 为 None 或指向目录内的 `index.m3u8`），仍允许重新定位主文件
        let fallback = at.playable_path.as_deref() != Some(path)
            && row
                .task
                .spec
                .hls()
                .is_some_and(|h| h.output.options().target.file().is_some());
        if fallback {
            more.push(MoreItem::LocateOutput);
        }
        more.push(MoreItem::RecheckOutput);
    }
    let has_media_process = row.task.status == Status::Done
        && row
            .present
            .as_ref()
            .and_then(|at| at.playable_path.as_deref().or(at.shown.as_deref()))
            .is_some_and(crate::toolbox::is_toolbox_media_file);
    if matches!(row.task.status, Status::Paused | Status::Queued) && row.idle() {
        more.push(MoreItem::ScheduleStart);
    }
    if can_proxy {
        more.push(MoreItem::EditTaskProxy);
    }

    let mut acts = vec![Act::Do(last, Rank::Minor)];
    match more.as_slice() {
        [] => {}
        [MoreItem::Action(action)]
            if !has_media_process
                && !(row.task.status == Status::Done && *action == Action::OpenSourcePage)
                && !(!headers_front && *action == Action::EditHeaders) =>
        {
            acts.push(Act::Do(*action, Rank::Minor));
        }
        _ => acts.push(Act::More(more)),
    }
    if offer_direct_retry {
        acts.push(Act::RetryDirectProxy);
    }
    if has_media_process {
        acts.push(Act::MediaProcess);
    }
    acts.extend(second.map(|action| Act::Do(action, Rank::Secondary)));
    acts.extend(first.map(|action| {
        let rank = if webview2_missing || clip_reconfigure.is_some() {
            Rank::Secondary
        } else {
            match action {
                // 不催着做的：任务照这样留着就好，或做了也不一定有用
                Action::Pause | Action::StopSeeding | Action::EditHeaders => Rank::Secondary,
                _ => Rank::Primary,
            }
        };
        Act::Do(action, rank)
    }));
    if let Some(adjust_clip) = clip_reconfigure {
        acts.push(Act::ReconfigureClip { adjust_clip });
    } else if webview2_missing {
        acts.push(Act::DownloadWebView2);
    }
    acts
}

/// macOS「完全磁盘访问权限」失败页（稿 `D3`）的操作排布：
/// - 未点过「打开系统设置」：`[放弃任务, (打开插件设置)?, 改用内置网页登录, 打开系统设置(主)]`；
/// - 点过「打开系统设置」且无需重开：`[放弃任务, 更多(改用内置网页登录、打开插件设置?), 打开系统设置(次), 重新检查并继续(主)]`；
/// - 点过「打开系统设置」且需要重开：`[放弃任务, 更多(打开系统设置、改用内置网页登录、打开插件设置?), 重新检查并继续(次), 重新打开 Solen(主)]`。
pub(super) fn disk_access_acts(
    state: &crate::disk_access::TaskGuideState,
    plugin: Option<String>,
    site_cookie_extension: bool,
) -> Vec<Act> {
    let mut acts = vec![DISCARD];
    if state.opened {
        let mut more = Vec::new();
        if state.needs_relaunch {
            more.push(MoreItem::OpenDiskAccessSettings);
        }
        if site_cookie_extension {
            more.push(MoreItem::Action(Action::RequestExtensionCookies));
        }
        more.push(MoreItem::SwitchToBuiltinLogin);
        if let Some(id) = plugin {
            more.push(MoreItem::ViewPlugin { id, settings: true });
        }
        acts.push(Act::More(more));
        if state.needs_relaunch {
            acts.push(Act::RecheckDiskAccess { primary: false });
            acts.push(Act::RelaunchForDiskAccess { primary: true });
        } else {
            acts.push(Act::OpenDiskAccessSettings { primary: false });
            acts.push(Act::RecheckDiskAccess { primary: true });
        }
    } else {
        if let Some(id) = plugin {
            acts.push(Act::ViewPlugin { id, settings: true });
        }
        if site_cookie_extension {
            acts.push(Act::Do(Action::RequestExtensionCookies, Rank::Secondary));
        }
        acts.push(Act::SwitchToBuiltinLogin {
            rank: Rank::Secondary,
        });
        acts.push(Act::OpenDiskAccessSettings { primary: true });
    }
    acts
}

/// 换源操作排布：
/// - 存在未确认差异时：`[放弃任务, 换一个地址, 重新下载 · 另存]`；
/// - 待换源时在「更多」中收纳直接「重试」、来源页「打开来源页」、可改请求头任务的「修改请求头 / 粘贴 curl 并重试」与「任务代理…」；
/// - 403 且当前生效代理非直连（非多路复用插件）时提供「改用直连重试」；
/// - 右侧主动作去重：输入框有内容时以「核对并继续」为主；否则有认领插件时仅展示单一插件重解析主按钮，无插件但有来源页时展示从来源页重新取址，两者皆无时展示「核对并继续」。
pub(super) fn source_acts(row: &Row, around: &Around<'_>) -> Vec<Act> {
    let mut acts = vec![DISCARD];
    if row.unconfirmed_source.is_some() {
        acts.push(Act::ReplaceTryAnother);
        acts.push(Act::ReplaceRedownload);
        return acts;
    }
    let has_source_page = row.task.spec.openable_source_page().is_some();
    let has_headers = row.task.can_edit_headers();
    let can_proxy =
        row.idle() && !row.logging_in() && row.task.can_set_proxy() && !around.plugin_multiplex;
    let offer_direct_retry = can_proxy
        && !around.effective_proxy_direct
        && matches!(&row.task.status, Status::Failed(f) if f.kind == FailureKind::Status(403));

    let mut more = vec![MoreItem::Action(Action::Resume)];
    if around.site_cookie_extension {
        more.push(MoreItem::Action(Action::RequestExtensionCookies));
    }
    if has_source_page {
        more.push(MoreItem::Action(Action::OpenSourcePage));
    }
    if has_headers {
        more.push(MoreItem::Action(Action::EditHeaders));
        more.push(MoreItem::Action(Action::PasteCurl));
    }
    if can_proxy {
        more.push(MoreItem::EditTaskProxy);
    }
    if more.len() == 1 {
        acts.push(Act::Do(Action::Resume, Rank::Minor));
    } else {
        acts.push(Act::More(more));
    }
    if offer_direct_retry {
        acts.push(Act::RetryDirectProxy);
    }

    let plugin = around.replaceable_plugin.as_deref();
    if around.has_replace_input {
        if let Some(name) = plugin {
            acts.push(Act::ReplaceViaPlugin {
                name: name.to_owned(),
                primary: false,
            });
        } else if has_source_page {
            acts.push(Act::ReplaceFromSourcePage { primary: false });
        }
        acts.push(Act::ReplaceSubmitInput);
    } else if let Some(name) = plugin {
        acts.push(Act::ReplaceViaPlugin {
            name: name.to_owned(),
            primary: true,
        });
    } else if has_source_page {
        acts.push(Act::ReplaceFromSourcePage { primary: true });
    } else {
        acts.push(Act::ReplaceSubmitInput);
    }
    acts
}

#[cfg(test)]
mod tests {
    use solen_app::{Failure, FailureKind};

    use super::*;
    use crate::stage::testing::around;
    use crate::tasks::{Present, sample::row};

    /// 主操作在最右、放弃在最左，可设代理时任务代理收纳进「更多」。
    #[test]
    fn the_first_action_is_on_the_right() {
        let mut failed = row(
            Status::Failed(Failure {
                kind: FailureKind::OutputTaken,
                message: String::new(),
                detail: None,
            }),
            false,
            None,
        );
        let a = around();
        assert_eq!(
            planned(&failed, &a),
            [
                DISCARD,
                Act::More(vec![
                    MoreItem::Action(Action::EditHeaders),
                    MoreItem::EditTaskProxy,
                ]),
                Act::Do(Action::OpenFolder, Rank::Secondary),
                Act::Do(Action::Resume, Rank::Primary),
            ]
        );
        failed.task.status = Status::Running;
        assert_eq!(
            planned(&failed, &a),
            [DISCARD, Act::Do(Action::Pause, Rank::Secondary)]
        );
    }

    #[test]
    fn http_404_offers_primary_retry_and_demotes_headers_to_more() {
        let mut pending_404 = row(
            Status::Failed(Failure {
                kind: FailureKind::Status(404),
                message: "HTTP 状态 404".into(),
                detail: None,
            }),
            false,
            None,
        );
        pending_404.task.spec.kind = solen_app::Kind::Pending(solen_app::PendingSpec {
            folder: "/m".into(),
            auto_categorize: true,
            torrent_info_hash: None,
        });
        pending_404.task.work_dir = None;
        let mut a = around();
        assert_eq!(
            planned(&pending_404, &a),
            [
                DISCARD,
                Act::More(vec![
                    MoreItem::Action(Action::EditHeaders),
                    MoreItem::EditTaskProxy,
                ]),
                Act::Do(Action::Resume, Rank::Primary),
            ]
        );
        // 即使不能设代理，非鉴权失败的请求头操作也留在「更多」而非展回底栏
        a.plugin_multiplex = true;
        assert_eq!(
            planned(&pending_404, &a),
            [
                DISCARD,
                Act::More(vec![MoreItem::Action(Action::EditHeaders)]),
                Act::Do(Action::Resume, Rank::Primary),
            ]
        );
        // 403 鉴权失败仍将粘贴 curl 与改请求头排在前列
        let forbidden = row(
            Status::Failed(Failure {
                kind: FailureKind::Status(403),
                message: "HTTP 状态 403".into(),
                detail: None,
            }),
            false,
            None,
        );
        assert_eq!(
            planned(&forbidden, &a),
            [
                DISCARD,
                Act::Do(Action::Resume, Rank::Minor),
                Act::Do(Action::EditHeaders, Rank::Secondary),
                Act::Do(Action::PasteCurl, Rank::Primary),
            ]
        );
        // 不可恢复失败不给重试，请求头留在「更多」
        let unrecoverable = row(
            Status::Failed(Failure {
                kind: FailureKind::Unrecoverable,
                message: "bad".into(),
                detail: None,
            }),
            false,
            None,
        );
        assert_eq!(
            planned(&unrecoverable, &a),
            [
                Act::Do(Action::Discard, Rank::Primary),
                Act::More(vec![MoreItem::Action(Action::EditHeaders)]),
            ]
        );
    }

    #[test]
    fn missing_outputs_offer_recovery_instead_of_playback() {
        let mut done = row(Status::Done, false, None);
        let a = around();
        assert_eq!(planned(&done, &a), [Act::Do(Action::Forget, Rank::Minor)]);
        done.present = Some(Present {
            playable: false,
            playable_path: None,
            openable: false,
            open_risky: false,
            issue: None,
            shown: None,
            has_sidecars: false,
        });
        assert_eq!(
            planned(&done, &a),
            [
                Act::Do(Action::Forget, Rank::Minor),
                Act::LocateOutput,
                Act::RecheckOutput,
                Act::Redownload,
            ]
        );
        // 主视频已被移走但关联外挂字幕仍留在磁盘时，仍提供连同文件删除以清理外挂字幕
        done.present = Some(Present {
            playable: false,
            playable_path: None,
            openable: false,
            open_risky: false,
            issue: None,
            shown: None,
            has_sidecars: true,
        });
        assert_eq!(
            planned(&done, &a),
            [
                Act::Do(Action::DeleteFiles, Rank::Minor),
                Act::Do(Action::Forget, Rank::Minor),
                Act::LocateOutput,
                Act::RecheckOutput,
                Act::Redownload,
            ]
        );
    }

    #[test]
    fn source_acts_deduplicate_plugin_replace_preserve_headers_and_switch_on_input() {
        let mut expired = row(
            Status::Failed(Failure {
                kind: FailureKind::Status(403),
                message: "HTTP 状态 403".into(),
                detail: None,
            }),
            false,
            Some(10),
        );
        let mut a = around();
        // 无来源页、无插件、非直连 403：更多保留重试/改请求头/curl/代理，操作栏带直连重试与核对并继续
        assert_eq!(
            source_acts(&expired, &a),
            [
                DISCARD,
                Act::More(vec![
                    MoreItem::Action(Action::Resume),
                    MoreItem::Action(Action::EditHeaders),
                    MoreItem::Action(Action::PasteCurl),
                    MoreItem::EditTaskProxy,
                ]),
                Act::RetryDirectProxy,
                Act::ReplaceSubmitInput,
            ]
        );
        // 有来源页与认领插件：不再与来源页重取址并列，只保留单一插件重解析主按钮
        expired.task.spec.source_page =
            Some(hs_m3u8_core::Url::parse("https://portal.example/dl").unwrap());
        a.replaceable_plugin = Some("示例插件".into());
        a.effective_proxy_direct = true;
        assert_eq!(
            source_acts(&expired, &a),
            [
                DISCARD,
                Act::More(vec![
                    MoreItem::Action(Action::Resume),
                    MoreItem::Action(Action::OpenSourcePage),
                    MoreItem::Action(Action::EditHeaders),
                    MoreItem::Action(Action::PasteCurl),
                    MoreItem::EditTaskProxy,
                ]),
                Act::ReplaceViaPlugin {
                    name: "示例插件".into(),
                    primary: true,
                },
            ]
        );
        // 换源输入框非空时：主按钮动态切为「核对并继续」，插件重解析退为次操作
        a.has_replace_input = true;
        assert_eq!(
            source_acts(&expired, &a),
            [
                DISCARD,
                Act::More(vec![
                    MoreItem::Action(Action::Resume),
                    MoreItem::Action(Action::OpenSourcePage),
                    MoreItem::Action(Action::EditHeaders),
                    MoreItem::Action(Action::PasteCurl),
                    MoreItem::EditTaskProxy,
                ]),
                Act::ReplaceViaPlugin {
                    name: "示例插件".into(),
                    primary: false,
                },
                Act::ReplaceSubmitInput,
            ]
        );
    }

    #[test]
    fn disk_access_acts_promote_recheck_and_relaunch_after_opening_system_settings() {
        let initial = crate::disk_access::TaskGuideState::default();
        assert_eq!(
            disk_access_acts(&initial, Some("demo".into()), false),
            [
                DISCARD,
                Act::ViewPlugin {
                    id: "demo".into(),
                    settings: true,
                },
                Act::SwitchToBuiltinLogin {
                    rank: Rank::Secondary,
                },
                Act::OpenDiskAccessSettings { primary: true },
            ]
        );
        assert_eq!(
            disk_access_acts(&initial, Some("demo".into()), true),
            [
                DISCARD,
                Act::ViewPlugin {
                    id: "demo".into(),
                    settings: true,
                },
                Act::Do(Action::RequestExtensionCookies, Rank::Secondary),
                Act::SwitchToBuiltinLogin {
                    rank: Rank::Secondary,
                },
                Act::OpenDiskAccessSettings { primary: true },
            ]
        );
        let opened_only = crate::disk_access::TaskGuideState {
            opened: true,
            recheck_denied: None,
            needs_relaunch: false,
        };
        assert_eq!(
            disk_access_acts(&opened_only, Some("demo".into()), false),
            [
                DISCARD,
                Act::More(vec![
                    MoreItem::SwitchToBuiltinLogin,
                    MoreItem::ViewPlugin {
                        id: "demo".into(),
                        settings: true,
                    },
                ]),
                Act::OpenDiskAccessSettings { primary: false },
                Act::RecheckDiskAccess { primary: true },
            ]
        );
        let opened_relaunch = crate::disk_access::TaskGuideState {
            opened: true,
            recheck_denied: Some("系统拒绝访问 Chrome 数据目录".into()),
            needs_relaunch: true,
        };
        assert_eq!(
            disk_access_acts(&opened_relaunch, Some("demo".into()), false),
            [
                DISCARD,
                Act::More(vec![
                    MoreItem::OpenDiskAccessSettings,
                    MoreItem::SwitchToBuiltinLogin,
                    MoreItem::ViewPlugin {
                        id: "demo".into(),
                        settings: true,
                    },
                ]),
                Act::RecheckDiskAccess { primary: false },
                Act::RelaunchForDiskAccess { primary: true },
            ]
        );
    }

    #[test]
    fn unresumable_webview2_missing_task_still_offers_download_button() {
        let mut failed = row(
            Status::Failed(Failure {
                kind: FailureKind::Network,
                message: crate::pages::engine::webview2_missing_message(),
                detail: None,
            }),
            false,
            None,
        );
        failed.task.work_dir = None;
        let acts = planned(&failed, &around());
        assert_eq!(acts.first(), Some(&Act::Do(Action::Forget, Rank::Minor)));
        assert_eq!(acts.last(), Some(&Act::DownloadWebView2));
    }

    #[test]
    fn done_stage_orders_play_open_and_reveal_with_executable_safety() {
        let a = around();

        // 1. 直链 .mp4 完成：主按钮 Play，次按钮 Reveal，「更多」含移除与无损工具箱入口
        let mut mp4 = row(Status::Done, false, None);
        mp4.task.spec.kind = solen_app::Kind::File(solen_app::FileSpec {
            path: "/m/clip.mp4".into(),
            expected: solen_app::Expected::default(),
            chunk_size: None,
        });
        mp4.present = Some(Present {
            playable: true,
            playable_path: Some("/m/clip.mp4".into()),
            openable: false,
            open_risky: false,
            shown: Some("/m/clip.mp4".into()),
            has_sidecars: false,
            issue: None,
        });
        assert_eq!(
            planned(&mp4, &a),
            [
                Act::Do(Action::DeleteFiles, Rank::Minor),
                Act::More(vec![MoreItem::Action(Action::Forget)]),
                Act::MediaProcess,
                Act::Do(Action::Reveal, Rank::Secondary),
                Act::Do(Action::Play, Rank::Primary),
            ]
        );

        // 2. 普通 .pdf 单文件：主按钮 Open，次按钮 Reveal
        let mut pdf = row(Status::Done, false, None);
        pdf.task.spec.kind = solen_app::Kind::File(solen_app::FileSpec {
            path: "/m/manual.pdf".into(),
            expected: solen_app::Expected::default(),
            chunk_size: None,
        });
        pdf.present = Some(Present {
            playable: false,
            playable_path: None,
            openable: true,
            open_risky: false,
            shown: Some("/m/manual.pdf".into()),
            has_sidecars: false,
            issue: None,
        });
        assert_eq!(
            planned(&pdf, &a),
            [
                Act::Do(Action::DeleteFiles, Rank::Minor),
                Act::Do(Action::Forget, Rank::Minor),
                Act::Do(Action::Reveal, Rank::Secondary),
                Act::Do(Action::Open, Rank::Primary),
            ]
        );

        // 3. 高风险 .exe 可执行单文件：主按钮保持 Reveal，Open 退为次按钮（底栏同时可见、防误触）
        let mut exe = row(Status::Done, false, None);
        exe.task.spec.kind = solen_app::Kind::File(solen_app::FileSpec {
            path: "/m/setup.exe".into(),
            expected: solen_app::Expected::default(),
            chunk_size: None,
        });
        exe.present = Some(Present {
            playable: false,
            playable_path: None,
            openable: true,
            open_risky: true,
            shown: Some("/m/setup.exe".into()),
            has_sidecars: false,
            issue: None,
        });
        assert_eq!(
            planned(&exe, &a),
            [
                Act::Do(Action::DeleteFiles, Rank::Minor),
                Act::Do(Action::Forget, Rank::Minor),
                Act::Do(Action::Open, Rank::Secondary),
                Act::Do(Action::Reveal, Rank::Primary),
            ]
        );

        // 4. 多集视频种子（目录，playable=false, openable=false）：仅 Reveal（Seed/Forget 收归更多）
        let mut multi_bt = row(Status::Done, false, None);
        multi_bt.task.spec.kind = solen_app::Kind::Torrent(solen_app::TorrentSpec {
            info_hash: "0".repeat(40),
            root: "/m/Season1".into(),
            sequential: false,
            prioritize_first_last: false,
        });
        multi_bt.present = Some(Present {
            playable: false,
            playable_path: None,
            openable: false,
            open_risky: false,
            shown: Some("/m/Season1".into()),
            has_sidecars: false,
            issue: None,
        });
        assert_eq!(
            planned(&multi_bt, &a),
            [
                Act::Do(Action::DeleteFiles, Rank::Minor),
                Act::Do(Action::Forget, Rank::Minor),
                Act::Do(Action::Seed, Rank::Secondary),
                Act::Do(Action::Reveal, Rank::Primary),
            ]
        );

        // 5. 含唯一视频的种子：主按钮 Play，次按钮 Reveal，Seed/Forget 进更多
        let mut single_video_bt = row(Status::Done, false, None);
        single_video_bt.task.spec.kind = solen_app::Kind::Torrent(solen_app::TorrentSpec {
            info_hash: "0".repeat(40),
            root: "/m/MovieDir".into(),
            sequential: false,
            prioritize_first_last: false,
        });
        single_video_bt.present = Some(Present {
            playable: true,
            playable_path: Some("/m/MovieDir/movie.mkv".into()),
            openable: false,
            open_risky: false,
            shown: Some("/m/MovieDir".into()),
            has_sidecars: false,
            issue: None,
        });
        assert_eq!(
            planned(&single_video_bt, &a),
            [
                Act::Do(Action::DeleteFiles, Rank::Minor),
                Act::More(vec![
                    MoreItem::Action(Action::Seed),
                    MoreItem::Action(Action::Forget),
                ]),
                Act::MediaProcess,
                Act::Do(Action::Reveal, Rank::Secondary),
                Act::Do(Action::Play, Rank::Primary),
            ]
        );
    }

    #[test]
    fn legacy_unbound_cloud_task_keeps_playback_and_reveal_when_done_and_binds_when_unfinished() {
        let mut a = around();
        let legacy_cloud_spec = solen_app::Kind::Cloud(solen_app::CloudSpec {
            provider: solen_app::CloudProvider::PikPak,
            plugin: None,
            user: "legacy-user".into(),
            job: Some("job-1".into()),
            before: None,
            folder: "/m".into(),
            root: Some("/m/legacy_movie.mp4".into()),
        });

        // 1. 已下载完成的历史未绑定插件云离线任务：必须完整恢复播放、在文件夹中显示、媒体处理与删除文件
        let mut done_cloud = row(Status::Done, false, None);
        done_cloud.task.spec.url = hs_m3u8_core::Url::parse(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
        )
        .unwrap();
        done_cloud.task.spec.kind = legacy_cloud_spec.clone();
        done_cloud.present = Some(Present {
            playable: true,
            playable_path: Some("/m/legacy_movie.mp4".into()),
            openable: false,
            open_risky: false,
            shown: Some("/m/legacy_movie.mp4".into()),
            has_sidecars: false,
            issue: None,
        });
        assert_eq!(
            planned(&done_cloud, &a),
            [
                Act::Do(Action::DeleteFiles, Rank::Minor),
                Act::More(vec![MoreItem::Action(Action::Forget)]),
                Act::MediaProcess,
                Act::Do(Action::Reveal, Rank::Secondary),
                Act::Do(Action::Play, Rank::Primary),
            ]
        );

        // 2. 未完成的未绑定插件云离线任务：无可用云插件时引导安装，有已就绪云插件时引导绑定继续
        let mut unfinished_cloud = row(
            Status::Failed(Failure {
                kind: FailureKind::CloudLogin,
                message: "需绑定云离线插件".into(),
                detail: None,
            }),
            false,
            None,
        );
        unfinished_cloud.task.spec.url = done_cloud.task.spec.url.clone();
        unfinished_cloud.task.spec.kind = legacy_cloud_spec;
        assert_eq!(
            planned(&unfinished_cloud, &a),
            [
                DISCARD,
                Act::Do(Action::LocalTorrent, Rank::Secondary),
                Act::OpenCloudPlugins { primary: true },
            ]
        );

        // 3. 已安装但尚未登录的云离线插件：生成专用 CloudPluginSignIn（跳转插件详情页登录，绝不误走舞台等待态 PluginLogin）
        a.cloud_plugins = vec![solen_app::CloudPluginOption {
            plugin_id: "pikpak-cloud".into(),
            name: "PikPak".into(),
            schemes: vec![solen_app::plugin::CloudScheme::Magnet],
            requires_account: true,
            account_id: None,
            ready: false,
        }];
        assert_eq!(
            planned(&unfinished_cloud, &a),
            [
                DISCARD,
                Act::Do(Action::LocalTorrent, Rank::Secondary),
                Act::CloudPluginSignIn {
                    plugin_id: "pikpak-cloud".into(),
                    name: "PikPak".into(),
                },
            ]
        );

        // 4. 已登录就绪的云离线插件：一键绑定并继续
        a.cloud_plugins[0].account_id = Some("acc-1".into());
        a.cloud_plugins[0].ready = true;
        assert_eq!(
            planned(&unfinished_cloud, &a),
            [
                DISCARD,
                Act::Do(Action::LocalTorrent, Rank::Secondary),
                Act::BindCloudPlugin {
                    plugin_id: "pikpak-cloud".into(),
                    account_id: Some("acc-1".into()),
                    name: "PikPak".into(),
                    primary: true,
                },
            ]
        );
    }
}
