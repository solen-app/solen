//! 要用户在网页里动手：过人机验证、登录、播放视频、自己打开网页找流。网页显示着时占满舞台，这里给标题一行要写的
//! （[`Heading`]）；用户收起网页时是普通的舞台。定下的任务到网页里登录时还有网页打开之前与登录好了之后的样子
//! （[`logging_in`]）。

use hs_dlx_app::{Ask, Offer, PageAsk, Step, StreamOption};
use hs_dlx_scene::Mode;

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
    /// 登录用的网页：由用户说登录好了或不登录了
    pub login: bool,
}

/// 停在网页上的任务 `row` 的标题一行；`offer` 不是要用户在网页里动手的为 None。
pub fn heading(row: &Row, offer: &Offer) -> Option<Heading> {
    let title = &row.task.spec.title;
    match offer {
        Offer::Page(ask) => Some(Heading {
            title: match ask {
                PageAsk::Challenge => "需要完成人机验证",
                PageAsk::Login => "需要登录网站",
                PageAsk::Play => "需要在网页中播放视频",
            },
            detail: format!("{title} · {}", format::source(&row.task.spec.url)),
            steps: steps::waiting(row, Ask::Page(*ask), &steps::stages(row)),
            usable: None,
            login: *ask == PageAsk::Login,
        }),
        Offer::Browsing(streams) => Some(Heading {
            title: "选择视频流",
            detail: format!("{title} · {}", found(streams)),
            steps: steps::waiting(row, Ask::Stream, &["下载"]),
            usable: Some(streams.iter().filter(|one| one.probed.is_ok()).count()),
            login: false,
        }),
        _ => None,
    }
}

/// 网页收起着。
pub(super) fn folded(row: &Row, offer: &Offer) -> Scene {
    let (what, line, ask) = match offer {
        Offer::Page(ask) => (
            match ask {
                PageAsk::Challenge => "人机验证",
                PageAsk::Login => "登录网站",
                PageAsk::Play => "播放视频",
            },
            "网页已收起".to_owned(),
            Ask::Page(*ask),
        ),
        Offer::Browsing(streams) => (
            "选择视频流",
            format!("网页已收起 · {}", found(streams)),
            Ask::Stream,
        ),
        _ => unreachable!("只对要用户在网页里动手的调用"),
    };
    let readout = Readout {
        state: "等你处理".into(),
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
                Act::ShowPage,
            ],
        )
    }
}

/// 定下的任务 `row` 到网页里登录、走到 `step`（没报来时为 None）：排着网页的名额，或登录好了正要继续。
pub(super) fn logging_in(row: &Row, step: Option<&Step>) -> Scene {
    let (big, line) = match step {
        Some(Step::PageQueued { away: true, .. }) => ("等待网页", "打开主窗口后继续".to_owned()),
        Some(Step::PageQueued { ahead, .. }) if *ahead > 0 => {
            ("等待网页", format!("前面 {ahead} 个"))
        }
        Some(Step::Starting) => ("正在继续", String::new()),
        Some(_) | None => ("等待网页", String::new()),
    };
    Scene::new(
        Readout {
            state: "登录网站".into(),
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
        0 => "尚未找到视频流".to_owned(),
        count => format!("已找到 {count} 条"),
    }
}
