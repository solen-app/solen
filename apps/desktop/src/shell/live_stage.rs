//! 「等待开播」直播预约右侧舞台：
//! 遵循日蚀/血月单一光源美学，展示直播间标题与来源、守候脉冲圆盘与倒计时读数、
//! 四步流程条、四格核心配置读数（检测间隔、自动分段、录完后处理、最近检测）、保存目录与异常诊断，
//! 底栏提供信号摘要、「复制直播地址」、「取消预约 / 移除预约」与「立即检测」主操作。

use std::time::Duration;

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, IntoElement as _, ParentElement as _, Styled as _,
    canvas, div, point, px,
};
use hs_m3u8_core::Url;
use solen_app::{LiveReservation, LiveReservationStatus};
use solen_scene::Mode;

use super::Shell;
use super::skeleton::{BACK_TOP, BOTTOM, Layout};
use crate::backdrop;
use crate::stage::{self, Big, Readout};
use crate::ui::TITLE_HEIGHT;
use crate::widgets::{self, Button, Kind, Line, Size, Stat, Step, ring};
use crate::{clock, format, theme};

const TITLE_TOP: f32 = 20.;
const TITLE_WIDTH: f32 = 380.;
const SINGLE_TITLE_TOP: f32 = 106.;
const BELOW_DISC: f32 = 24.;
const HALO_OFFSET: f32 = 8.;

/// 提取直播预约的展示标题（未填写标题时回退为来源域名或短地址）。
pub(super) fn reservation_display_title(res: &LiveReservation) -> String {
    let trimmed = res.title.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    if let Ok(parsed) = Url::parse(&res.url) {
        let host = format::source(&parsed);
        if !host.is_empty() {
            return tr_format!("{host} 直播", "{host} 直播", "{host} live");
        }
    }
    tr!("直播预约", "直播預約", "Live reservation").to_owned()
}

/// 提取直播预约的来源主机名（解析失败时返回精简地址）。
pub(super) fn reservation_source_label(url: &str) -> String {
    if let Ok(parsed) = Url::parse(url) {
        let host = format::source(&parsed);
        if !host.is_empty() {
            return host;
        }
    }
    let stripped = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .unwrap_or(url.trim());
    stripped.split('/').next().unwrap_or(stripped).to_owned()
}

/// 将持久化的直播预约错误描述按当前界面语言本地化（未知诊断原文原样保留）。
pub(super) fn localize_live_reservation_error(raw: &str) -> String {
    localize_live_reservation_error_for(raw, crate::i18n::current())
}

fn localize_live_reservation_error_for(raw: &str, lang: solen_app::Language) -> String {
    use solen_app::Language;
    let pick = |hans: &'static str, hant: &'static str, en: &'static str| match lang {
        Language::Hans => hans.to_owned(),
        Language::Hant => hant.to_owned(),
        Language::English => en.to_owned(),
    };
    let trimmed = raw.trim();
    match trimmed {
        "超过最长等待时间，直播间仍未开播" => pick(
            "超过最长等待时间，直播间仍未开播",
            "超過最長等待時間，直播間仍未開播",
            "Maximum wait time exceeded; stream has not started",
        ),
        "超过最长等待时间，直播间未恢复开播" => pick(
            "超过最长等待时间，直播间未恢复开播",
            "超過最長等待時間，直播間未恢復開播",
            "Maximum wait time exceeded; stream did not resume",
        ),
        "直播地址无效" => pick("直播地址无效", "直播網址無效", "Invalid live stream URL"),
        "目标地址为点播内容而非直播流，已停止预约监测" => pick(
            "目标地址为点播内容而非直播流，已停止预约监测",
            "目標網址為點播內容而非直播串流，已停止預約監測",
            "Target URL is on-demand media rather than a live stream; monitoring stopped",
        ),
        "探活超时，将在下个周期重试" => pick(
            "探活超时，将在下个周期重试",
            "探活逾時，將在下個週期重試",
            "Stream check timed out; retrying next cycle",
        ),
        "分段切换时拉起新录制失败，等待重连" => pick(
            "分段切换时拉起新录制失败，等待重连",
            "分段切換時拉起新錄製失敗，等待重連",
            "Failed to start next segment; waiting to reconnect",
        ),
        "关联录制任务已由用户手动暂停" => pick(
            "关联录制任务已由用户手动暂停",
            "關聯錄製任務已由使用者手動暫停",
            "Associated recording task was paused manually",
        ),
        "录制中断，等待自动重连" => pick(
            "录制中断，等待自动重连",
            "錄製中斷，等待自動重連",
            "Recording interrupted; waiting to reconnect",
        ),
        "直播录制异常中断" => pick(
            "直播录制异常中断",
            "直播錄製異常中斷",
            "Live recording ended unexpectedly",
        ),
        _ => {
            if let Some(rest) = trimmed.strip_prefix("开播后自动建单失败：") {
                return match lang {
                    Language::Hans => format!("开播后自动建单失败：{rest}"),
                    Language::Hant => format!("開播後自動建立任務失敗：{rest}"),
                    Language::English => {
                        format!("Could not create recording task after stream started: {rest}")
                    }
                };
            }
            if let Some(rest) = trimmed.strip_prefix("尚未开播或流不可达：") {
                return match lang {
                    Language::Hans => format!("尚未开播或流不可达：{rest}"),
                    Language::Hant => format!("尚未開播或串流不可達：{rest}"),
                    Language::English => format!("Stream offline or unreachable: {rest}"),
                };
            }
            trimmed.to_owned()
        }
    }
}

/// 将直播预约绑定的后处理预设 ID 格式化为展示名称。
pub(super) fn reservation_postprocess_label(
    preset_id: Option<&str>,
    presets: &[solen_app::PipelinePreset],
) -> String {
    match preset_id {
        None => {
            let auto_count = presets.iter().filter(|p| p.auto_trigger.is_auto()).count();
            if auto_count > 0 {
                tr_format!(
                    "按自动规则 ({auto_count})",
                    "按自動規則 ({auto_count})",
                    "Auto rules ({auto_count})"
                )
            } else {
                tr!("按自动规则", "按自動規則", "Auto rules").to_owned()
            }
        }
        Some("none") => tr!("不做后处理", "不做後處理", "None").to_owned(),
        Some(id) => presets
            .iter()
            .find(|p| p.id == id)
            .map(crate::toolbox::display_preset_name)
            .unwrap_or_else(|| id.to_owned()),
    }
}

impl Shell {
    /// 渲染选中「等待开播」直播预约时的右侧舞台。
    pub(super) fn render_live_reservation_stage(
        &self,
        res: &LiveReservation,
        layout: Layout,
        cx: &Context<Self>,
    ) -> Div {
        let tasks = self.tasks.read(cx);
        let rid = res.id;
        let probing = tasks.is_live_reservation_probing(rid);
        let failed = res.status == LiveReservationStatus::Failed;
        let now_unix = clock::unix_now();

        let tone = if failed { theme::warn() } else { theme::live() };
        let mode = if failed {
            Mode::Failed { progress: None }
        } else {
            Mode::Recording {
                hour: 0.0,
                rate: 0.0,
            }
        };

        let readout = if probing {
            Readout {
                state: tr!("正在检测", "正在檢測", "Checking").into(),
                tone: theme::live(),
                big: Big::Phrase(tr!("连接直播源…", "連線直播源…", "Probing stream…").to_owned()),
                line: tr!(
                    "检测到开播将立即建立录制任务",
                    "偵測到開播將立即建立錄製任務",
                    "Recording starts automatically once live"
                )
                .to_owned(),
            }
        } else if failed {
            Readout {
                state: tr!("预约已停止", "預約已停止", "Stopped").into(),
                tone: theme::warn(),
                big: Big::Phrase(tr!("未能开始录制", "未能開始錄製", "Did not start").to_owned()),
                line: tr!(
                    "可点击下方「立即检测」重新开启守候",
                    "可點擊下方「立即檢測」重新開啟守候",
                    "Click Check Now below to resume monitoring"
                )
                .to_owned(),
            }
        } else if res.status == LiveReservationStatus::Waiting && res.start_at > now_unix {
            let left_secs = (res.start_at - now_unix).max(0) as u64;
            let start_clock =
                clock::local(res.start_at, "%H:%M").unwrap_or_else(|| "--:--".to_owned());
            Readout {
                state: tr!("等待定时", "等待定時", "Scheduled").into(),
                tone: theme::live(),
                big: Big::Figure {
                    number: format::clock(Duration::from_secs(left_secs)),
                    unit: None,
                },
                line: tr_format!(
                    "将于 {start_clock} 开始轮询开播状态",
                    "將於 {start_clock} 開始輪詢開播狀態",
                    "Polling begins at {start_clock}"
                ),
            }
        } else {
            let next_in = res
                .last_probe_at
                .map(|last| (last + i64::from(res.poll_interval_secs) - now_unix).max(0) as u64)
                .unwrap_or(0);
            let line = if next_in > 0 {
                tr_format!(
                    "{next_in} 秒后自动重测 · 开播即录",
                    "{next_in} 秒後自動重測 · 開播即錄",
                    "Next check in {next_in}s · Auto-records when live"
                )
            } else {
                tr_format!(
                    "每 {} 秒自动检测 · 开播即录",
                    "每 {} 秒自動檢測 · 開播即錄",
                    "Checks every {}s · Auto-records when live",
                    res.poll_interval_secs
                )
            };
            Readout {
                state: tr!("等待开播", "等待開播", "Awaiting live").into(),
                tone: theme::live(),
                big: Big::Phrase(tr!("暂未开播", "暫未開播", "Offline").to_owned()),
                line,
            }
        };

        let (center, radius) = (layout.center, layout.radius);
        let disc = stage::disc(
            point(px(center.0), px(center.1)),
            radius,
            mode,
            stage::readout(&readout, radius),
            cx,
        );
        let halo_center =
            backdrop::shown_disc(cx).map_or(point(px(center.0), px(center.1)), |(shown, _)| shown);
        let halo_radius = px(radius + HALO_OFFSET);
        let sentinel_halo = (!failed).then(|| {
            let ring_color = theme::alpha(theme::live(), if probing { 0.48 } else { 0.22 });
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _| {
                    ring::arc(bounds, 1.2, 0., 1., ring_color, window);
                },
            )
            .absolute()
            .left(halo_center.x - halo_radius)
            .top(halo_center.y - halo_radius)
            .size(halo_radius * 2.)
            .into_any_element()
        });

        let steps: Vec<(gpui_kit::SharedString, Step)> = vec![
            (tr!("预约待命", "預約待命", "Scheduled").into(), Step::Done),
            (
                tr!("检测开播", "檢測開播", "Probing").into(),
                if failed { Step::Stopped } else { Step::Now },
            ),
            (tr!("自动录制", "自動錄製", "Record").into(), Step::Waiting),
            (
                tr!("录完后处理", "錄完後處理", "Post-process").into(),
                Step::Waiting,
            ),
        ];

        let split_stat = match res.segment_minutes {
            Some(mins) => Stat::new(tr!("自动分段", "自動分段", "Auto split"), mins.to_string())
                .unit(tr!("分钟", "分鐘", "min")),
            None => Stat::new(
                tr!("自动分段", "自動分段", "Auto split"),
                tr!("不分段", "不分段", "Continuous"),
            ),
        };
        let pp_label = reservation_postprocess_label(
            res.postprocess_preset_id.as_deref(),
            tasks.pipeline_presets(),
        );
        let last_checked = res
            .last_probe_at
            .and_then(|ts| clock::local(ts, "%H:%M:%S"))
            .unwrap_or_else(|| tr!("尚未检测", "尚未檢測", "Pending").to_owned());
        let stats = vec![
            Stat::new(
                tr!("检测间隔", "檢測間隔", "Check interval"),
                res.poll_interval_secs.to_string(),
            )
            .unit(tr!("秒", "秒", "s")),
            split_stat,
            Stat::new(tr!("录完后处理", "錄完後處理", "Post-process"), pp_label),
            Stat::new(tr!("最近检测", "最近檢測", "Last checked"), last_checked),
        ];
        let stat_cols = if layout.single { 2 } else { 4 };

        let folder_shown = format::path(&res.folder, self.home.as_deref());
        let mut notes: Vec<AnyElement> = Vec::new();
        notes.push(
            widgets::note(
                tr_format!(
                    "开播后保存至 {folder_shown} · 直播地址 {}",
                    "開播後儲存至 {folder_shown} · 直播網址 {}",
                    "Saves to {folder_shown} · Stream {}",
                    format::middle_ellipsis(&res.url, 56)
                ),
                false,
            )
            .into_any_element(),
        );
        if let Some(end_at) = res.end_at
            && let Some(end_clock) = clock::local(end_at, "%m-%d %H:%M")
        {
            notes.push(
                widgets::note(
                    tr_format!(
                        "定时截止时刻：{end_clock}",
                        "定時截止時刻：{end_clock}",
                        "Scheduled end: {end_clock}"
                    ),
                    false,
                )
                .into_any_element(),
            );
        }
        if let Some(err) = res.last_error.as_deref().filter(|s| !s.trim().is_empty()) {
            let localized_err = localize_live_reservation_error(err);
            notes.push(
                widgets::note(
                    tr_format!(
                        "最近检测反馈：{localized_err}",
                        "最近檢測回饋：{localized_err}",
                        "Last check note: {localized_err}"
                    ),
                    failed,
                )
                .into_any_element(),
            );
        }

        let signal_at = res
            .last_probe_at
            .or(Some(res.created_at))
            .and_then(|ts| clock::local(ts, "%H:%M:%S"))
            .unwrap_or_else(|| "—".to_owned());
        let signal_text = if probing {
            tr!(
                "正在检测直播源是否开播…",
                "正在檢測直播源是否開播…",
                "Checking whether the live stream has started…"
            )
            .to_owned()
        } else if failed {
            res.last_error
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(localize_live_reservation_error)
                .unwrap_or_else(|| {
                    tr!(
                        "直播预约已停止等待",
                        "直播預約已停止等待",
                        "Live reservation stopped"
                    )
                    .to_owned()
                })
        } else if res.last_probe_at.is_some() {
            tr!(
                "最近一次检测暂未开播，继续后台守候",
                "最近一次檢測暫未開播，繼續背景守候",
                "Stream still offline on last check; continuing background watch"
            )
            .to_owned()
        } else {
            tr!(
                "直播预约已建立，后台守候开播中",
                "直播預約已建立，背景守候開播中",
                "Live reservation created; awaiting stream start"
            )
            .to_owned()
        };
        let make_record = || {
            widgets::record(
                "live-res-record",
                vec![Line {
                    at: signal_at.clone().into(),
                    text: signal_text.clone().into(),
                    repeat: 1,
                    warn: failed,
                }],
            )
        };

        let url_to_copy = res.url.clone();
        let copy_btn = Button::new(
            "live-stage-copy-url",
            tr!("复制直播地址", "複製直播網址", "Copy stream URL"),
            Kind::Text,
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            crate::clipboard::write_text(url_to_copy.clone(), cx);
            this.tell(
                tr!(
                    "已复制直播流地址",
                    "已複製直播串流網址",
                    "Live stream URL copied"
                )
                .to_owned(),
                cx,
            );
        }));

        let is_active = res.status.is_active();
        let cancel_or_remove_btn = if is_active {
            Button::new(
                "live-stage-cancel",
                tr!("取消预约", "取消預約", "Cancel reservation"),
                Kind::Secondary,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.tasks.update(cx, |tasks, cx| {
                    tasks.cancel_live_reservation(rid, cx);
                });
            }))
        } else {
            Button::new(
                "live-stage-remove",
                tr!("移除预约", "移除預約", "Remove reservation"),
                Kind::Secondary,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.tasks.update(cx, |tasks, cx| {
                    tasks.remove_live_reservation(rid, cx);
                });
            }))
        };

        let probe_btn = Button::new(
            "live-stage-probe-now",
            if probing {
                tr!("检测中…", "檢測中…", "Checking…")
            } else {
                tr!("立即检测", "立即檢測", "Check now")
            },
            Kind::Primary,
        )
        .size(Size::Large)
        .fill(theme::live())
        .disabled(probing)
        .on_click(cx.listener(move |this, _, _, cx| {
            this.tasks.update(cx, |tasks, cx| {
                tasks.probe_live_reservation_now(rid, cx);
            });
        }));

        let mut content: Vec<AnyElement> = Vec::with_capacity(3);
        content.push(widgets::stats(stats, stat_cols).into_any_element());
        content.push(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .children(notes)
                .into_any_element(),
        );
        if layout.single {
            content.push(make_record().into_any_element());
        }

        let below_top = center.1 + radius + BELOW_DISC;
        let below = div()
            .absolute()
            .left(px(layout.left))
            .right(px(layout.margin()))
            .top(px(below_top))
            .bottom(px(BOTTOM))
            .flex()
            .flex_col()
            .justify_end()
            .gap(px(20.))
            .child(widgets::steps(steps, tone).flex_none())
            .child(
                div()
                    .h_auto()
                    .pr(px(14.))
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .children(content)
                    .overflow_y_scrollbar()
                    .id(("live-stage-content", rid.0 as u64)),
            )
            .child(div().flex_none().h(px(1.)).bg(theme::rule()))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_end()
                    .justify_end()
                    .gap(px(24.))
                    .when(!layout.single, |foot| {
                        foot.child(make_record().flex_1().min_w_0())
                    })
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(10.))
                            .child(copy_btn)
                            .child(cancel_or_remove_btn)
                            .child(probe_btn),
                    ),
            );

        let title_text = reservation_display_title(res);
        let source_host = reservation_source_label(&res.url);
        let subtitle_text = format!(
            "{source_host} · {}",
            tr!("直播预约", "直播預約", "Live reservation")
        );
        let (title_top, title_w, lines) = if layout.single {
            (SINGLE_TITLE_TOP, layout.right - layout.left, 1)
        } else {
            (TITLE_HEIGHT + TITLE_TOP + 30., TITLE_WIDTH, 2)
        };
        let title_block = div()
            .absolute()
            .left(px(layout.left))
            .top(px(title_top))
            .w(px(title_w))
            .child(
                div()
                    .text_size(px(20.))
                    .line_height(px(26.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .line_clamp(lines)
                    .child(title_text),
            )
            .child(
                div()
                    .mt(px(4.))
                    .text_size(px(12.))
                    .text_color(theme::ink_2())
                    .truncate()
                    .child(subtitle_text),
            );

        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .child(self.stage_ground(layout))
            .when(layout.single, |stage| {
                stage.child(
                    div()
                        .absolute()
                        .left(px(layout.left))
                        .top(px(BACK_TOP))
                        .child(
                            Button::new(
                                "live-back-to-list",
                                tr!("‹ 任务", "‹ 任務", "‹ Tasks"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.viewing = false;
                                cx.notify();
                            })),
                        ),
                )
            })
            .when(!layout.single, |stage| {
                stage.child(self.back_to_home_button(layout.left, TITLE_HEIGHT + 12., cx))
            })
            .child(title_block)
            .children(sentinel_halo)
            .child(disc)
            .child(below)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_reservation_errors_localize_across_all_three_languages() {
        assert_eq!(
            localize_live_reservation_error_for(
                "超过最长等待时间，直播间仍未开播",
                solen_app::Language::English,
            ),
            "Maximum wait time exceeded; stream has not started"
        );
        assert_eq!(
            localize_live_reservation_error_for(
                "尚未开播或流不可达：HTTP 404",
                solen_app::Language::English,
            ),
            "Stream offline or unreachable: HTTP 404"
        );
        assert_eq!(
            localize_live_reservation_error_for(
                "探活超时，将在下个周期重试",
                solen_app::Language::Hant,
            ),
            "探活逾時，將在下個週期重試"
        );
        assert_eq!(
            localize_live_reservation_error_for("直播地址无效", solen_app::Language::Hans,),
            "直播地址无效"
        );
    }
}
