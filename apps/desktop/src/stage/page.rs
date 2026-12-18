//! 要用户在网页里动手：过人机验证、登录、播放视频、自己打开网页找流。网页显示着时占满舞台，这里给标题一行要写的
//! （[`Heading`]）；用户收起网页时是普通的舞台。定下的任务到网页里登录时还有网页打开之前与登录好了之后的样子
//! （[`logging_in`]）。

use solen_app::{Ask, Offer, PageAsk, Step, StreamOption};
use solen_scene::Mode;

use super::{Act, Big, DISCARD, Readout, Scene, choose, steps, tone};
use crate::tasks::Row;
use crate::{format, theme};

/// 网页显示着时，它上面与下面写的。
pub struct Heading {
    pub title: &'static str,
    pub detail: String,
    pub steps: Vec<steps::Item>,
    /// 用户自己打开网页找流时：可用的有几条（一条也没有时还不能往下走）
    pub usable: Option<usize>,
    /// 登录或换源取址用的网页：左侧不给一键删除已下内容的「放弃任务」，改为安全关页
    pub login: bool,
    /// 是否展示「已登录，继续」按钮（过期签名直链/清单从独立来源页重新取址时需在页内触发下载或播放，不诱导重打旧过期地址）
    pub can_continue_login: bool,
}

/// 停在网页上的任务 `row` 的标题一行；`offer` 不是要用户在网页里动手的为 None。
pub fn heading(row: &Row, offer: &Offer) -> Option<Heading> {
    let title = &row.task.spec.title;
    let separate_source_refresh = super::can_replace_source(row)
        && !matches!(row.task.spec.kind, solen_app::Kind::Web(_))
        && row
            .task
            .spec
            .openable_source_page()
            .is_some_and(|page| page != &row.task.spec.url);
    match offer {
        Offer::Page(ask) => Some(Heading {
            title: match ask {
                PageAsk::Challenge => tr!(
                    "需要完成人机验证",
                    "需要完成人機驗證",
                    "Complete human verification"
                ),
                PageAsk::Login if separate_source_refresh => tr!(
                    "在来源页重新获取下载地址",
                    "在來源頁重新取得下載位址",
                    "Refresh download link on source page"
                ),
                PageAsk::Login => tr!("需要登录网站", "需要登入網站", "Sign in on the site"),
                PageAsk::Play => tr!(
                    "需要在网页中播放视频",
                    "需要在網頁中播放影片",
                    "Play the video on the page"
                ),
            },
            detail: format!(
                "{title} · {}",
                format::source(
                    row.task
                        .spec
                        .openable_source_page()
                        .filter(|_| separate_source_refresh)
                        .unwrap_or(&row.task.spec.url)
                )
            ),
            steps: steps::waiting(row, Ask::Page(*ask), &steps::stages(row)),
            usable: None,
            login: *ask == PageAsk::Login,
            can_continue_login: *ask == PageAsk::Login && !separate_source_refresh,
        }),
        Offer::Browsing(streams) => Some(Heading {
            title: tr!("选择视频流", "選擇影音串流", "Choose stream"),
            detail: format!("{title} · {}", found(streams)),
            steps: steps::waiting(row, Ask::Stream, &[tr!("下载", "下載", "Download")]),
            usable: Some(streams.iter().filter(|one| one.probed.is_ok()).count()),
            login: false,
            can_continue_login: false,
        }),
        _ => None,
    }
}

/// 网页收起着。
pub(super) fn folded(row: &Row, offer: &Offer) -> Scene {
    let (what, line, ask) = match offer {
        Offer::Page(ask) => (
            match ask {
                PageAsk::Challenge => tr!("人机验证", "人機驗證", "Verification"),
                PageAsk::Login => tr!("登录网站", "登入網站", "Sign in to site"),
                PageAsk::Play => tr!("播放视频", "播放影片", "Play video"),
            },
            tr!("网页已收起", "網頁已收起", "Page hidden").to_owned(),
            Ask::Page(*ask),
        ),
        Offer::Browsing(streams) => (
            tr!("选择视频流", "選擇影音串流", "Choose stream"),
            tr_format!(
                "网页已收起 · {}",
                "網頁已收起 · {}",
                "Page hidden · {}",
                found(streams)
            ),
            Ask::Stream,
        ),
        _ => unreachable!("只对要用户在网页里动手的调用"),
    };
    let readout = Readout {
        state: tr!("等你处理", "等你處理", "Needs attention").into(),
        tone: theme::warn(),
        big: Big::Phrase(what.to_owned()),
        line,
    };
    Scene {
        mode: Mode::Asking,
        ..choose::waiting(
            readout,
            steps::waiting(row, ask, &steps::stages(row)),
            None,
            // 登录用的网页不给放弃任务（定下的任务放弃即删掉已下载的内容），给不登录
            vec![
                if ask == Ask::Page(PageAsk::Login) {
                    Act::SkipLogin
                } else {
                    DISCARD
                },
                Act::Do(solen_app::Action::Pause, super::Rank::Secondary),
                Act::ShowPage,
            ],
        )
    }
}

/// 定下的任务 `row` 到网页里登录、走到 `step`（没报来时为 None）：排着网页的名额，或登录好了正要继续。
pub(super) fn logging_in(row: &Row, step: Option<&Step>) -> Scene {
    let (big, line) = match step {
        Some(Step::PageQueued { away: true, .. }) => (
            tr!("等待网页", "等待網頁", "Waiting for browser"),
            tr!(
                "打开主窗口后继续",
                "開啟主視窗後繼續",
                "Open the main window to resume"
            )
            .to_owned(),
        ),
        Some(Step::PageQueued { ahead, .. }) if *ahead > 0 => (
            tr!("等待网页", "等待網頁", "Waiting for browser"),
            tr_format!("前面 {ahead} 个", "前面 {ahead} 個", "{ahead} ahead"),
        ),
        Some(Step::Starting) => (tr!("正在继续", "正在繼續", "Resuming"), String::new()),
        Some(_) | None => (
            tr!("等待网页", "等待網頁", "Waiting for browser"),
            String::new(),
        ),
    };
    Scene::new(
        Readout {
            state: tr!("登录网站", "登入網站", "Sign in to site").into(),
            tone: tone(),
            big: Big::Phrase(big.to_owned()),
            line,
        },
        Mode::Preparing,
        steps::waiting(row, Ask::Page(PageAsk::Login), &steps::stages(row)),
    )
}

/// 在网页里找到几条流。
fn found(streams: &[StreamOption]) -> String {
    match streams.len() {
        0 => tr!("尚未找到视频流", "尚未找到影音串流", "No streams yet").to_owned(),
        count => tr_format!("已找到 {count} 条", "已找到 {count} 條", "{count} found"),
    }
}
