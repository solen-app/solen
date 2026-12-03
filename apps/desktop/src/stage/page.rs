//! 要用户在网页里动手：过人机验证、播放视频、自己打开网页找流。网页显示着时占满舞台，这里给标题一行要写的
//! （[`Heading`]）；用户收起网页时是普通的舞台。

use hs_dlx_app::{Ask, Offer, PageAsk, StreamOption};
use hs_dlx_scene::Mode;

use super::{Act, Big, Readout, Scene, choose, steps};
use crate::tasks::Row;
use crate::{format, theme};

/// 网页显示着时，它上面与下面写的。
pub struct Heading {
    pub title: &'static str,
    pub detail: String,
    pub steps: Vec<steps::Item>,
    /// 用户自己打开网页找流时：可用的有几条（一条也没有时还不能往下走）
    pub usable: Option<usize>,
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
            steps: steps::waiting(row, Ask::Page(*ask), &["下载"]),
            usable: None,
        }),
        Offer::Browsing(streams) => Some(Heading {
            title: "选择视频流",
            detail: format!("{title} · {}", found(streams)),
            steps: steps::waiting(row, Ask::Stream, &["下载"]),
            usable: Some(streams.iter().filter(|one| one.probed.is_ok()).count()),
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
            steps::waiting(row, ask, &["下载"]),
            None,
            vec![Act::Discard { confirm: false }, Act::ShowPage],
        )
    }
}

/// 在网页里找到几条流。
fn found(streams: &[StreamOption]) -> String {
    match streams.len() {
        0 => "尚未找到视频流".to_owned(),
        count => format!("已找到 {count} 条"),
    }
}
