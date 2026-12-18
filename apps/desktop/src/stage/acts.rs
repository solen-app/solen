//! 操作一行里的操作：服务排定的（[`solen_app::plan`]）按先后分成主、次与「更多」，最左是放弃或从列表移除；等用户的
//! 舞台自己列出。

use solen_app::{Action, Situation, Status, plan};

use crate::tasks::Row;

/// 舞台上的一个操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Do(Action, Rank),
    RecheckOutput,
    LocateOutput,
    /// 放不下的其余操作（两个以上），点开后在按钮上方列出
    More(Vec<Action>),
    /// 把还没定下的磁力任务交给 PikPak 云离线
    Offload,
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
    RecheckDiskAccess,
    /// macOS 完全磁盘访问权限失败页（稿 D3）：重新打开 Solen 并在重开后自动重试一次
    RelaunchForDiskAccess,
    /// macOS 完全磁盘访问权限失败页（稿 D3）：改用内置网页登录
    SwitchToBuiltinLogin {
        rank: Rank,
    },
    /// macOS 完全磁盘访问权限失败页（稿 D3）：「更多 ▾」菜单（收纳改用内置网页登录、打开插件设置与重开入口）
    DiskAccessMore {
        plugin: Option<String>,
        relaunch: bool,
    },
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

/// 服务给任务 `row` 排定的操作，从左到右。
pub(super) fn planned(row: &Row, plugin_installable: bool) -> Vec<Act> {
    let mut actions = plan(
        &row.task,
        Situation {
            recording: row.recording(),
            offered: false,
            logging_in: row.logging_in(),
            // 应用启动时即注册了网页宿主
            pages: true,
            plugin_installable,
        },
    )
    .actions;
    if row.task.status == Status::Done
        && let Some(present) = &row.present
    {
        actions.retain(|action| match action {
            Action::Play => present.playable,
            Action::Reveal | Action::Seed => present.shown.is_some(),
            _ => true,
        });
    }
    let last = actions
        .pop()
        .expect("放弃或从列表移除总在最后：只有正在放弃的任务没有操作，它的状态不在这里");
    if row.task.status == Status::Done && row.present.as_ref().is_none_or(|p| p.shown.is_none()) {
        let mut acts = vec![Act::Do(last, Rank::Minor)];
        acts.extend(
            actions
                .into_iter()
                .filter(|a| matches!(a, Action::OpenSourcePage | Action::StopSeeding))
                .map(|a| Act::Do(a, Rank::Secondary)),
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
        }
        return acts;
    }
    if actions.is_empty() {
        return vec![Act::Do(last, Rank::Primary)];
    }
    let mut rest = actions.into_iter();
    let first = rest.next();
    let second = rest.next();
    let more: Vec<Action> = rest.collect();
    let mut acts = vec![Act::Do(last, Rank::Minor)];
    match more[..] {
        [] => {}
        [action] if row.task.status == Status::Done && action == Action::OpenSourcePage => {
            acts.push(Act::More(more));
        }
        [action] => acts.push(Act::Do(action, Rank::Minor)),
        _ => acts.push(Act::More(more)),
    }
    acts.extend(second.map(|action| Act::Do(action, Rank::Secondary)));
    acts.extend(first.map(|action| {
        let rank = match action {
            // 不催着做的：任务照这样留着就好，或做了也不一定有用
            Action::Pause | Action::StopSeeding | Action::EditHeaders => Rank::Secondary,
            _ => Rank::Primary,
        };
        Act::Do(action, rank)
    }));
    acts
}

/// macOS「完全磁盘访问权限」失败页（稿 `D3`）的操作排布：
/// - 未点过「打开系统设置」：`[放弃任务, (打开插件设置)?, 改用内置网页登录, 打开系统设置(主)]`；
/// - 点过「打开系统设置」：`[放弃任务, 更多 ▾(改用内置网页登录、打开插件设置、需重开时含重新打开 Solen), 打开系统设置(次), 重新检查并继续(主)]`。
pub(super) fn disk_access_acts(
    state: &crate::disk_access::TaskGuideState,
    plugin: Option<String>,
) -> Vec<Act> {
    let mut acts = vec![DISCARD];
    if state.opened {
        acts.push(Act::DiskAccessMore {
            plugin,
            relaunch: state.needs_relaunch,
        });
        acts.push(Act::OpenDiskAccessSettings { primary: false });
        acts.push(Act::RecheckDiskAccess);
    } else {
        if let Some(id) = plugin {
            acts.push(Act::ViewPlugin { id, settings: true });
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
/// - 待换源时保留直接「重试」（及有来源页时的系统浏览器「打开来源页」）在操作栏左侧次要/更多槽位，
///   右侧按实际具备的来源依次展示：① 有 `source_page` 时「从来源页重新取址」为主操作；
///   ② 有认领插件时展示「交给〈插件名〉重新解析」（与 ① 并列时为次操作，单独存在时为主操作）；
///   ③ 两者皆无时以提交换源输入框的「核对并继续」为主操作。
pub(super) fn source_acts(row: &Row, replaceable_plugin: Option<&str>) -> Vec<Act> {
    let mut acts = vec![DISCARD];
    if row.unconfirmed_source.is_some() {
        acts.push(Act::ReplaceTryAnother);
        acts.push(Act::ReplaceRedownload);
        return acts;
    }
    let has_source_page = row.task.spec.openable_source_page().is_some();
    if has_source_page {
        acts.push(Act::More(vec![Action::Resume, Action::OpenSourcePage]));
    } else {
        acts.push(Act::Do(Action::Resume, Rank::Minor));
    }
    match (has_source_page, replaceable_plugin) {
        (true, Some(name)) => {
            acts.push(Act::ReplaceViaPlugin {
                name: name.to_owned(),
                primary: false,
            });
            acts.push(Act::ReplaceFromSourcePage { primary: true });
        }
        (true, None) => {
            acts.push(Act::ReplaceFromSourcePage { primary: true });
        }
        (false, Some(name)) => {
            acts.push(Act::ReplaceViaPlugin {
                name: name.to_owned(),
                primary: true,
            });
        }
        (false, None) => {
            acts.push(Act::ReplaceSubmitInput);
        }
    }
    acts
}

#[cfg(test)]
mod tests {
    use solen_app::{Failure, FailureKind};

    use super::*;
    use crate::tasks::{Present, sample::row};

    /// 主操作在最右、放弃在最左，第三个起只有一个时直接列出。
    #[test]
    fn the_first_action_is_on_the_right() {
        let mut failed = row(
            Status::Failed(Failure {
                kind: FailureKind::OutputTaken,
                message: String::new(),
            }),
            false,
            None,
        );
        assert_eq!(
            planned(&failed, false),
            [
                DISCARD,
                Act::Do(Action::EditHeaders, Rank::Minor),
                Act::Do(Action::OpenFolder, Rank::Secondary),
                Act::Do(Action::Resume, Rank::Primary),
            ]
        );
        failed.task.status = Status::Running;
        assert_eq!(
            planned(&failed, false),
            [DISCARD, Act::Do(Action::Pause, Rank::Secondary)]
        );
    }

    #[test]
    fn missing_outputs_offer_recovery_instead_of_playback() {
        let mut done = row(Status::Done, false, None);
        assert_eq!(
            planned(&done, false),
            [Act::Do(Action::Forget, Rank::Minor)]
        );
        done.present = Some(Present {
            playable: false,
            issue: None,
            shown: None,
        });
        assert_eq!(
            planned(&done, false),
            [
                Act::Do(Action::Forget, Rank::Minor),
                Act::LocateOutput,
                Act::RecheckOutput
            ]
        );
    }

    #[test]
    fn source_acts_preserve_retry_and_open_source_page_alongside_replace_entries() {
        let mut expired = row(
            Status::Failed(Failure {
                kind: FailureKind::Status(403),
                message: "HTTP 状态 403".into(),
            }),
            false,
            Some(10),
        );
        // 无来源页、无插件：保留低调「重试」与主操作「核对并继续」
        assert_eq!(
            source_acts(&expired, None),
            [
                DISCARD,
                Act::Do(Action::Resume, Rank::Minor),
                Act::ReplaceSubmitInput,
            ]
        );
        // 有来源页与认领插件：「更多」收纳「重试 + 系统浏览器打开来源页」，右侧并列插件重解析与来源页重取址
        expired.task.spec.source_page =
            Some(hs_m3u8_core::Url::parse("https://portal.example/dl").unwrap());
        assert_eq!(
            source_acts(&expired, Some("示例插件")),
            [
                DISCARD,
                Act::More(vec![Action::Resume, Action::OpenSourcePage]),
                Act::ReplaceViaPlugin {
                    name: "示例插件".into(),
                    primary: false,
                },
                Act::ReplaceFromSourcePage { primary: true },
            ]
        );
    }

    #[test]
    fn disk_access_acts_promote_recheck_after_opening_system_settings() {
        let initial = crate::disk_access::TaskGuideState::default();
        assert_eq!(
            disk_access_acts(&initial, Some("demo".into())),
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
        let opened = crate::disk_access::TaskGuideState {
            opened: true,
            recheck_denied: Some("系统拒绝访问 Chrome 数据目录".into()),
            needs_relaunch: true,
        };
        assert_eq!(
            disk_access_acts(&opened, Some("demo".into())),
            [
                DISCARD,
                Act::DiskAccessMore {
                    plugin: Some("demo".into()),
                    relaunch: true,
                },
                Act::OpenDiskAccessSettings { primary: false },
                Act::RecheckDiskAccess,
            ]
        );
    }
}
