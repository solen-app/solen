//! 「下载」一组里管粘贴之后怎么走的几行：开始前先停下确认、内置网页同时开几个、画质怎么排。

use std::num::NonZeroU32;

use gpui_kit::{Context, Div, ParentElement as _, Styled as _, div, px};
use solen_app::web::Preference;
use solen_app::{Error, Service, StreamPlayerMode};

use super::{SettingsView, row};
use crate::widgets::{self, Toward};

/// 存着的。
pub(super) struct Flow {
    pub confirm: bool,
    pub preference: Preference,
    pub max_height: Option<NonZeroU32>,
    pub stream_player: StreamPlayerMode,
    /// 哪一行最近一次没存进去与原因
    pub error: Option<(Line, String)>,
}

/// 这里的一行。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Line {
    Confirm,
    Pages,
    Preference,
    MaxHeight,
    StreamPlayer,
}

impl SettingsView {
    /// 换一项：`save` 存进了才换（`change`）。
    fn pick_flow(
        &mut self,
        line: Line,
        save: impl FnOnce(&Service) -> Result<(), Error>,
        change: impl FnOnce(&mut Flow),
        cx: &mut Context<Self>,
    ) {
        match save(self.tasks.read(cx).service()) {
            Ok(()) => {
                self.flow.error = None;
                change(&mut self.flow);
            }
            Err(error) => self.flow.error = Some((line, crate::i18n::error(&error))),
        }
        cx.notify();
    }

    /// 没存进去的原因写在它那一行的选项下面。
    fn flow_choices(&self, line: Line, chips: Vec<gpui_kit::Stateful<Div>>) -> Div {
        let error = self
            .flow
            .error
            .as_ref()
            .filter(|(at, _)| *at == line)
            .map(|(_, reason)| widgets::error_text(reason.clone()));
        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(div().flex().flex_wrap().gap(px(8.)).children(chips))
            .children(error)
    }

    pub(super) fn render_confirm(&self, cx: &mut Context<Self>) -> Div {
        let chips = [
            (
                "confirm-off",
                tr!("无歧义直接开始", "無歧義直接開始", "Auto-start unambiguous"),
                false,
            ),
            (
                "confirm-on",
                tr!("全部先确认", "全部先確認", "Always confirm first"),
                true,
            ),
        ]
        .map(|(id, label, value)| {
            widgets::chip(
                id,
                label,
                self.flow.confirm == value,
                Toward::Right,
                cx.listener(move |this, _, _, cx| {
                    this.pick_flow(
                        Line::Confirm,
                        |service| service.set_confirm_before_start(value),
                        |flow| flow.confirm = value,
                        cx,
                    )
                }),
            )
        });
        row(
            tr!("开始下载", "開始下載", "Start download"),
            Some(tr!(
                "默认无歧义直接开始：单文件及命中画质上限与偏好的单个视频会跳过画质与保存位置确认立即下载；多来源、多文件或重名时仍停下询问。选择全部先确认则每个任务下载前均先停下核对。",
                "預設無歧義直接開始：單一檔案及命中畫質上限與偏好的單部影片會跳過畫質與儲存位置確認立即下載；多來源、多檔案或重名時仍停下詢問。選擇全部先確認則每個任務下載前均先停下核對。",
                "Default auto-start begins single files and single videos matching your quality limit immediately without pausing at the quality or folder screen; multiple sources, multi-file torrents, or duplicates still pause. Choose Always confirm first to review every task before downloading."
            )),
            self.flow_choices(Line::Confirm, chips.into()),
        )
    }

    pub(super) fn render_pages(&self, cx: &mut Context<Self>) -> Div {
        let pages = self.tasks.read(cx).web_pages();
        let chips = solen_app::Settings::WEB_PAGES
            .map(|count| {
                widgets::chip(
                    ("web-pages", usize::from(count)),
                    tr_format!("{count} 个", "{count} 個", "{count}"),
                    pages == count,
                    Toward::Right,
                    cx.listener(move |this, _, _, cx| {
                        let saved = this
                            .tasks
                            .update(cx, |tasks, cx| tasks.set_web_pages(count, cx));
                        this.flow.error = saved.err().map(|reason| (Line::Pages, reason));
                        cx.notify();
                    }),
                )
            })
            .collect();
        row(
            tr!("内置网页", "內建網頁", "Browser pages"),
            Some(tr!(
                "同时打开的数量，超出的任务排队",
                "同時開啟的數量，超出的任務排隊",
                "Maximum open pages. Additional tasks wait in line."
            )),
            self.flow_choices(Line::Pages, chips),
        )
    }

    pub(super) fn render_preference(&self, cx: &mut Context<Self>) -> Div {
        let chips = [
            (
                "web-compatible",
                tr!("兼容优先", "相容優先", "Compatibility"),
                Preference::Compatible,
            ),
            (
                "web-quality",
                tr!("画质优先", "畫質優先", "Quality"),
                Preference::Quality,
            ),
        ]
        .map(|(id, label, value)| {
            widgets::chip(
                id,
                label,
                self.flow.preference == value,
                Toward::Right,
                cx.listener(move |this, _, _, cx| {
                    this.pick_flow(
                        Line::Preference,
                        |service| service.set_web_preference(value),
                        |flow| flow.preference = value,
                        cx,
                    )
                }),
            )
        });
        row(
            tr!("画质取向", "畫質取向", "Quality preference"),
            Some(tr!(
                "适用于直链流媒体与网页视频；兼容优先为 H.264 与 AAC，画质优先多为 AV1 或 VP9",
                "適用於直鏈串流與網頁影片；相容優先為 H.264 與 AAC，畫質優先多為 AV1 或 VP9",
                "Applies to direct streams and web videos. Compatibility favors H.264 and AAC; Quality favors higher bitrate or AV1/VP9."
            )),
            self.flow_choices(Line::Preference, chips.into()),
        )
    }

    pub(super) fn render_max_height(&self, cx: &mut Context<Self>) -> Div {
        let presets: [(Option<u32>, &str); 7] = [
            (None, tr!("不限", "不限", "No limit")),
            (Some(2160), "2160p"),
            (Some(1440), "1440p"),
            (Some(1080), "1080p"),
            (Some(720), "720p"),
            (Some(480), "480p"),
            (Some(360), "360p"),
        ];
        let chips = presets
            .into_iter()
            .map(|(height, label)| {
                let value = height.and_then(NonZeroU32::new);
                widgets::chip(
                    (
                        "max-height",
                        usize::try_from(height.unwrap_or(0)).unwrap_or(0),
                    ),
                    label,
                    self.flow.max_height == value,
                    Toward::Right,
                    cx.listener(move |this, _, _, cx| {
                        this.pick_flow(
                            Line::MaxHeight,
                            |service| service.set_max_height(value),
                            |flow| flow.max_height = value,
                            cx,
                        )
                    }),
                )
            })
            .collect();
        row(
            tr!("画质上限", "畫質上限", "Quality limit"),
            Some(tr!(
                "按分辨率短边限制，所有候选均高于上限时自动选最低档",
                "按解析度短邊限制，所有候選均高於上限時自動選最低檔",
                "Limits by the shorter video edge. If all options exceed the limit, selects the lowest quality automatically."
            )),
            self.flow_choices(Line::MaxHeight, chips),
        )
    }

    pub(super) fn render_stream_player(&self, cx: &mut Context<Self>) -> Div {
        let chips = [
            (
                "stream-player-builtin",
                tr!("内置播放器", "內建播放器", "Built-in player"),
                StreamPlayerMode::BuiltIn,
            ),
            (
                "stream-player-external",
                tr!("本机外部播放器", "本機外部播放器", "External player"),
                StreamPlayerMode::External,
            ),
        ]
        .map(|(id, label, value)| {
            widgets::chip(
                id,
                label,
                self.flow.stream_player == value,
                Toward::Right,
                cx.listener(move |this, _, _, cx| {
                    this.pick_flow(
                        Line::StreamPlayer,
                        |service| service.set_stream_player(value),
                        |flow| flow.stream_player = value,
                        cx,
                    )
                }),
            )
        });
        row(
            tr!("边下边播播放器", "邊下邊播播放器", "Stream player"),
            Some(tr!(
                "内置播放器支持 MKV、HEVC、AV1 与内封字幕，并随应用主题实时联动；外部播放器自动检测 IINA、PotPlayer、VLC 或 mpv",
                "內建播放器支援 MKV、HEVC、AV1 與內封字幕，並隨應用程式主題即時聯動；外部播放器自動偵測 IINA、PotPlayer、VLC 或 mpv",
                "The built-in player supports MKV, HEVC, AV1 and embedded subtitles with live theme sync. External mode auto-detects IINA, PotPlayer, VLC or mpv."
            )),
            self.flow_choices(Line::StreamPlayer, chips.into()),
        )
    }
}
