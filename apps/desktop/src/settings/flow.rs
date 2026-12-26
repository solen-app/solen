//! 「下载」一组里管粘贴之后怎么走的几行：开始前先停下确认、内置网页同时开几个、画质怎么排。

use std::num::NonZeroU32;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::{
    AppContext as _, Context, Div, Entity, ParentElement as _, Styled as _, Subscription, Window,
    div, px,
};
use solen_app::web::Preference;
use solen_app::{Error, Service, Settings, StreamPlayerMode};

use super::{SettingsView, row};
use crate::widgets::{self, Button, Kind, Size, Toward};

/// 常用必选轨道语言快捷芯片列表。
const TRACK_LANG_PRESETS: [(&str, &str, &str, &str); 6] = [
    ("zh", "中文 (zh)", "中文 (zh)", "Chinese (zh)"),
    (
        "zh-Hans",
        "简体 (zh-Hans)",
        "簡體 (zh-Hans)",
        "Simplified (zh-Hans)",
    ),
    (
        "zh-Hant",
        "繁體 (zh-Hant)",
        "繁體 (zh-Hant)",
        "Traditional (zh-Hant)",
    ),
    ("en", "English (en)", "English (en)", "English (en)"),
    ("ja", "日本語 (ja)", "日本語 (ja)", "Japanese (ja)"),
    ("ko", "한국어 (ko)", "한국어 (ko)", "Korean (ko)"),
];

/// 存着的。
pub(super) struct Flow {
    pub confirm: bool,
    pub preference: Preference,
    pub max_height: Option<NonZeroU32>,
    pub stream_player: StreamPlayerMode,
    pub required_audio: Vec<String>,
    pub required_subtitles: Vec<String>,
    pub audio_lang_input: Entity<InputState>,
    pub subtitle_lang_input: Entity<InputState>,
    pub _subs: Vec<Subscription>,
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
    RequiredAudio,
    RequiredSubtitles,
}

impl Flow {
    pub(super) fn new(
        settings: &Settings,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) -> Self {
        let audio_text = settings.required_audio_languages.join(", ");
        let sub_text = settings.required_subtitle_languages.join(", ");
        let audio_lang_input = cx.new(|cx| {
            let st = crate::i18n::input(window, cx, || {
                tr!(
                    "自定义语言代码（逗号分隔，如 zh, en, ja）",
                    "自訂語言代碼（逗號分隔，如 zh, en, ja）",
                    "Custom BCP 47 tags (comma-separated, e.g. zh, en, ja)"
                )
            });
            if audio_text.is_empty() {
                st
            } else {
                st.default_value(audio_text)
            }
        });
        let subtitle_lang_input = cx.new(|cx| {
            let st = crate::i18n::input(window, cx, || {
                tr!(
                    "自定义语言代码（逗号分隔，如 zh-Hans, en）",
                    "自訂語言代碼（逗號分隔，如 zh-Hans, en）",
                    "Custom BCP 47 tags (comma-separated, e.g. zh-Hans, en)"
                )
            });
            if sub_text.is_empty() {
                st
            } else {
                st.default_value(sub_text)
            }
        });
        let sub_aud = cx.subscribe_in(
            &audio_lang_input,
            window,
            |this: &mut SettingsView, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.save_custom_required_audio(window, cx);
                }
            },
        );
        let sub_sub = cx.subscribe_in(
            &subtitle_lang_input,
            window,
            |this: &mut SettingsView, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.save_custom_required_subtitles(window, cx);
                }
            },
        );
        Self {
            confirm: settings.confirm_before_start,
            preference: settings.web_preference,
            max_height: settings.max_height,
            stream_player: settings.stream_player,
            required_audio: settings.required_audio_languages.clone(),
            required_subtitles: settings.required_subtitle_languages.clone(),
            audio_lang_input,
            subtitle_lang_input,
            _subs: vec![sub_aud, sub_sub],
            error: None,
        }
    }

    pub(super) fn follow(
        &mut self,
        settings: &Settings,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) {
        self.confirm = settings.confirm_before_start;
        self.preference = settings.web_preference;
        self.max_height = settings.max_height;
        self.stream_player = settings.stream_player;
        if self.required_audio != settings.required_audio_languages {
            self.required_audio = settings.required_audio_languages.clone();
            let text = self.required_audio.join(", ");
            self.audio_lang_input
                .update(cx, |st, cx| st.set_value(text, window, cx));
        }
        if self.required_subtitles != settings.required_subtitle_languages {
            self.required_subtitles = settings.required_subtitle_languages.clone();
            let text = self.required_subtitles.join(", ");
            self.subtitle_lang_input
                .update(cx, |st, cx| st.set_value(text, window, cx));
        }
    }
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

    fn toggle_required_lang_tag(
        &mut self,
        is_audio: bool,
        tag: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut current = if is_audio {
            self.flow.required_audio.clone()
        } else {
            self.flow.required_subtitles.clone()
        };
        match tag {
            None => current.clear(),
            Some(t) => {
                if let Some(pos) = current.iter().position(|x| x.eq_ignore_ascii_case(t)) {
                    current.remove(pos);
                } else {
                    current.push(t.to_owned());
                }
            }
        }
        let normalized = solen_app::normalize_track_languages(&current);
        self.apply_required_langs(is_audio, normalized, window, cx);
    }

    fn save_custom_required_audio(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.flow.audio_lang_input.read(cx).value().to_string();
        let parsed = solen_app::parse_track_languages_text(&raw);
        self.apply_required_langs(true, parsed, window, cx);
    }

    fn save_custom_required_subtitles(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.flow.subtitle_lang_input.read(cx).value().to_string();
        let parsed = solen_app::parse_track_languages_text(&raw);
        self.apply_required_langs(false, parsed, window, cx);
    }

    fn apply_required_langs(
        &mut self,
        is_audio: bool,
        parsed: Result<Vec<String>, solen_app::TrackLanguageError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let line = if is_audio {
            Line::RequiredAudio
        } else {
            Line::RequiredSubtitles
        };
        let normalized = match parsed {
            Ok(list) => list,
            Err(problem) => {
                self.flow.error = Some((line, crate::i18n::track_language_error(&problem)));
                cx.notify();
                return;
            }
        };
        let res = {
            let service = self.tasks.read(cx).service();
            if is_audio {
                service.set_required_audio_languages(normalized.clone())
            } else {
                service.set_required_subtitle_languages(normalized.clone())
            }
        };
        match res {
            Ok(()) => {
                self.flow.error = None;
                let text = normalized.join(", ");
                if is_audio {
                    self.flow.required_audio = normalized;
                    self.flow
                        .audio_lang_input
                        .update(cx, |st, cx| st.set_value(text, window, cx));
                } else {
                    self.flow.required_subtitles = normalized;
                    self.flow
                        .subtitle_lang_input
                        .update(cx, |st, cx| st.set_value(text, window, cx));
                }
            }
            Err(error) => {
                self.flow.error = Some((line, crate::i18n::error(&error)));
            }
        }
        cx.notify();
    }

    pub(super) fn render_required_audio_languages(&self, cx: &mut Context<Self>) -> Div {
        self.render_required_lang_row(true, cx)
    }

    pub(super) fn render_required_subtitle_languages(&self, cx: &mut Context<Self>) -> Div {
        self.render_required_lang_row(false, cx)
    }

    fn render_required_lang_row(&self, is_audio: bool, cx: &mut Context<Self>) -> Div {
        let (line, label_text, desc_text, active_tags, input_entity, prefix) = if is_audio {
            (
                Line::RequiredAudio,
                tr!("必选音轨语言", "必選音軌語言", "Required audio"),
                tr!(
                    "自动勾选匹配音轨；若来源缺少任一预设必选语言，将停在选轨界面醒目提示，绝不静默替换为其他语言。",
                    "自動勾選符合音軌；若來源缺少任一預設必選語言，將停在選軌介面醒目提示，絕不靜默替換為其他語言。",
                    "Preselects matching audio tracks. If any required language is missing, pauses at track selection with a warning instead of substituting another language."
                ),
                &self.flow.required_audio,
                &self.flow.audio_lang_input,
                "req-aud",
            )
        } else {
            (
                Line::RequiredSubtitles,
                tr!("必选字幕语言", "必選字幕語言", "Required subtitles"),
                tr!(
                    "自动勾选匹配字幕；若来源缺少任一预设必选字幕语言，将停在选轨界面提示用户确认。",
                    "自動勾選符合字幕；若來源缺少任一預設必選字幕語言，將停在選軌介面提示使用者確認。",
                    "Preselects matching subtitles. If any required subtitle language is missing, pauses at track selection for manual confirmation."
                ),
                &self.flow.required_subtitles,
                &self.flow.subtitle_lang_input,
                "req-sub",
            )
        };

        let mut chips = Vec::with_capacity(TRACK_LANG_PRESETS.len() + 1);
        chips.push(widgets::chip(
            gpui_kit::SharedString::from(format!("{prefix}-none")),
            tr!("不限", "不限", "Any"),
            active_tags.is_empty(),
            Toward::Right,
            cx.listener(move |this, _, window, cx| {
                this.toggle_required_lang_tag(is_audio, None, window, cx);
            }),
        ));
        for (idx, (tag, hans, hant, en)) in TRACK_LANG_PRESETS.iter().copied().enumerate() {
            let selected = active_tags.iter().any(|t| t.eq_ignore_ascii_case(tag));
            chips.push(widgets::chip(
                gpui_kit::SharedString::from(format!("{prefix}-{idx}")),
                tr!(hans, hant, en),
                selected,
                Toward::Right,
                cx.listener(move |this, _, window, cx| {
                    this.toggle_required_lang_tag(is_audio, Some(tag), window, cx);
                }),
            ));
        }

        let error = self
            .flow
            .error
            .as_ref()
            .filter(|(at, _)| *at == line)
            .map(|(_, reason)| widgets::error_text(reason.clone()));

        let apply_btn_id = gpui_kit::SharedString::from(format!("{prefix}-apply"));
        let body = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(div().flex().flex_wrap().gap(px(8.)).children(chips))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        widgets::input_frame()
                            .flex_1()
                            .min_w_0()
                            .max_w(px(340.))
                            .child(Input::new(input_entity).appearance(false)),
                    )
                    .child(
                        Button::new(apply_btn_id, tr!("保存", "儲存", "Save"), Kind::Secondary)
                            .size(Size::Small)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if is_audio {
                                    this.save_custom_required_audio(window, cx);
                                } else {
                                    this.save_custom_required_subtitles(window, cx);
                                }
                            })),
                    ),
            )
            .children(error);

        row(label_text, Some(desc_text), body)
    }
}
