//! 「队列与速度」一组：同时下载数、全局下载限速、内置网页数（第 6 批）。

use std::num::NonZeroU64;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::{
    AppContext as _, Context, Div, Entity, ParentElement as _, Styled as _, Subscription, Window,
    div, px,
};
use solen_app::Settings;

use super::{SettingsView, row};
use crate::theme;
use crate::widgets::{self, Toward};

/// 限速单位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeedUnit {
    Kbps,
    Mbps,
}

impl SpeedUnit {
    pub fn factor(self) -> f64 {
        match self {
            SpeedUnit::Kbps => 1_000.0,
            SpeedUnit::Mbps => 1_000_000.0,
        }
    }

    /// 将字节/秒拆成适合输入框显示的 `(数值文本, 单位)`。
    pub fn split(bps: u64) -> (String, SpeedUnit) {
        if bps >= 1_000_000 && bps.is_multiple_of(100_000) {
            let mb = bps as f64 / 1_000_000.0;
            let text = if (mb - mb.round()).abs() < 0.01 {
                format!("{:.0}", mb.round())
            } else {
                format!("{mb:.1}")
            };
            (text, SpeedUnit::Mbps)
        } else if bps >= 1_000_000 {
            (format!("{:.1}", bps as f64 / 1_000_000.0), SpeedUnit::Mbps)
        } else {
            let kb = (bps as f64 / 1_000.0).max(1.0);
            (format!("{:.0}", kb.round()), SpeedUnit::Kbps)
        }
    }

    /// 解析输入框中的正数为字节/秒。
    pub fn parse(text: &str, unit: SpeedUnit) -> Option<NonZeroU64> {
        let value: f64 = text.trim().parse().ok()?;
        if !value.is_finite() || value <= 0.0 {
            return None;
        }
        let bps = (value * unit.factor()).round();
        if bps < 1.0 || bps > (u64::MAX as f64) {
            return None;
        }
        NonZeroU64::new(bps as u64)
    }

    /// 切换单位时按实际速率等值换算输入框中的数值（如 8 MB/s -> 8000 KB/s，500 KB/s -> 0.5 MB/s）。
    pub fn convert(text: &str, from: SpeedUnit, to: SpeedUnit) -> Option<String> {
        if from == to {
            return None;
        }
        let value: f64 = text.trim().parse().ok()?;
        if !value.is_finite() || value <= 0.0 {
            return None;
        }
        let converted = value * (from.factor() / to.factor());
        if !converted.is_finite() || converted < 1e-6 {
            return None;
        }
        let formatted = if (converted - converted.round()).abs() < 1e-6 {
            format!("{:.0}", converted.round())
        } else {
            let s = format!("{converted:.6}");
            s.trim_end_matches('0').trim_end_matches('.').to_owned()
        };
        if formatted.is_empty() || formatted == "0" {
            return None;
        }
        Some(formatted)
    }
}

/// 常用全局/单任务限速值（MB/s）。
pub const COMMON_LIMITS_MB: [u64; 4] = [1, 5, 10, 20];

pub(super) struct QueueSettings {
    pub max_concurrent: u8,
    pub download_limit: Option<NonZeroU64>,
    pub limited: bool,
    pub unit: SpeedUnit,
    pub limit_input: Entity<InputState>,
    pub concurrent_error: Option<String>,
    pub limit_error: Option<String>,
    _typed: Subscription,
}

impl QueueSettings {
    pub fn new(settings: &Settings, window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        let (initial, unit) = match settings.download_limit {
            Some(bps) => SpeedUnit::split(bps.get()),
            None => ("8".to_owned(), SpeedUnit::Mbps),
        };
        let limit_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("8");
            state.set_value(initial, window, cx);
            state
        });
        let typed = cx.subscribe_in(
            &limit_input,
            window,
            |this: &mut SettingsView, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change | InputEvent::PressEnter { .. })
                    && this.queue.limited
                {
                    this.apply_typed_download_limit(cx);
                }
            },
        );
        Self {
            max_concurrent: settings.max_concurrent,
            download_limit: settings.download_limit,
            limited: settings.download_limit.is_some(),
            unit,
            limit_input,
            concurrent_error: None,
            limit_error: None,
            _typed: typed,
        }
    }

    pub fn follow(
        &mut self,
        settings: &Settings,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) {
        self.max_concurrent = settings.max_concurrent;
        if self.download_limit != settings.download_limit {
            self.download_limit = settings.download_limit;
            self.limited = settings.download_limit.is_some();
            if let Some(bps) = settings.download_limit {
                let (text, unit) = SpeedUnit::split(bps.get());
                self.unit = unit;
                self.limit_input
                    .update(cx, |input, cx| input.set_value(text, window, cx));
            }
        }
    }
}

impl SettingsView {
    fn set_max_concurrent(&mut self, limit: u8, cx: &mut Context<Self>) {
        match self
            .tasks
            .update(cx, |tasks, cx| tasks.set_max_concurrent(limit, cx))
        {
            Ok(()) => {
                self.queue.max_concurrent = limit;
                self.queue.concurrent_error = None;
            }
            Err(error) => self.queue.concurrent_error = Some(error),
        }
        cx.notify();
    }

    fn set_download_limit_mode(
        &mut self,
        limited: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !limited {
            self.save_download_limit(None, cx);
        } else if let Some(bps) =
            SpeedUnit::parse(&self.queue.limit_input.read(cx).value(), self.queue.unit)
        {
            self.save_download_limit(Some(bps), cx);
        } else {
            let default_bps = NonZeroU64::new(8_000_000).expect("非零常数");
            self.queue.unit = SpeedUnit::Mbps;
            self.queue
                .limit_input
                .update(cx, |input, cx| input.set_value("8".to_owned(), window, cx));
            self.save_download_limit(Some(default_bps), cx);
        }
    }

    fn set_download_limit_unit(
        &mut self,
        unit: SpeedUnit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let old = self.queue.unit;
        if old == unit {
            return;
        }
        let text = self.queue.limit_input.read(cx).value().to_string();
        self.queue.unit = unit;
        if let Some(converted) = SpeedUnit::convert(&text, old, unit) {
            self.queue
                .limit_input
                .update(cx, |input, cx| input.set_value(converted, window, cx));
        }
        if self.queue.limited {
            self.apply_typed_download_limit(cx);
        }
        cx.notify();
    }

    fn pick_common_download_limit(&mut self, mb: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.queue.unit = SpeedUnit::Mbps;
        self.queue
            .limit_input
            .update(cx, |input, cx| input.set_value(mb.to_string(), window, cx));
        self.save_download_limit(NonZeroU64::new(mb * 1_000_000), cx);
    }

    fn apply_typed_download_limit(&mut self, cx: &mut Context<Self>) {
        let text = self.queue.limit_input.read(cx).value().to_string();
        if let Some(bps) = SpeedUnit::parse(&text, self.queue.unit) {
            self.save_download_limit(Some(bps), cx);
        }
    }

    fn save_download_limit(&mut self, limit: Option<NonZeroU64>, cx: &mut Context<Self>) {
        match self
            .tasks
            .update(cx, |tasks, cx| tasks.set_download_limit(limit, cx))
        {
            Ok(()) => {
                self.queue.download_limit = limit;
                self.queue.limited = limit.is_some();
                self.queue.limit_error = None;
            }
            Err(error) => self.queue.limit_error = Some(error),
        }
        cx.notify();
    }

    /// 「同时下载」一行。
    pub(super) fn render_max_concurrent(&self, cx: &mut Context<Self>) -> Div {
        let chips = Settings::MAX_CONCURRENT.map(|count| {
            widgets::chip(
                ("max-concurrent", usize::from(count)),
                tr_format!("{count}", "{count}", "{count}"),
                self.queue.max_concurrent == count,
                Toward::Right,
                cx.listener(move |this, _, _, cx| this.set_max_concurrent(count, cx)),
            )
        });
        row(
            tr!("同时下载", "同時下載", "Concurrent downloads"),
            Some(tr!(
                "超出的任务进入排队；准备中、做种与直播录制不计入",
                "超出的任務進入排隊；準備中、做種與直播錄製不計入",
                "Extra tasks wait in queue. Preparing, seeding and live recordings do not count."
            )),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(div().flex().flex_wrap().gap(px(8.)).children(chips))
                .children(self.queue.concurrent_error.clone().map(widgets::error_text)),
        )
    }

    /// 「全局限速」一行。
    pub(super) fn render_download_limit(&self, cx: &mut Context<Self>) -> Div {
        let limited = self.queue.limited;
        let mode_chips = div()
            .flex()
            .flex_wrap()
            .gap(px(8.))
            .child(widgets::chip(
                "limit-off",
                tr!("不限", "不限", "Unlimited"),
                !limited,
                Toward::Right,
                cx.listener(|this, _, window, cx| this.set_download_limit_mode(false, window, cx)),
            ))
            .child(widgets::chip(
                "limit-on",
                tr!("限速", "限速", "Limit"),
                limited,
                Toward::Right,
                cx.listener(|this, _, window, cx| this.set_download_limit_mode(true, window, cx)),
            ));
        let editor = limited.then(|| {
            let current_mb = self
                .queue
                .download_limit
                .map(NonZeroU64::get)
                .filter(|bps| bps.is_multiple_of(1_000_000))
                .map(|bps| bps / 1_000_000);
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            widgets::input_frame()
                                .w(px(104.))
                                .child(Input::new(&self.queue.limit_input).appearance(false)),
                        )
                        .child(widgets::chip(
                            "limit-kb",
                            "KB/s",
                            self.queue.unit == SpeedUnit::Kbps,
                            Toward::Right,
                            cx.listener(|this, _, window, cx| {
                                this.set_download_limit_unit(SpeedUnit::Kbps, window, cx);
                            }),
                        ))
                        .child(widgets::chip(
                            "limit-mb",
                            "MB/s",
                            self.queue.unit == SpeedUnit::Mbps,
                            Toward::Right,
                            cx.listener(|this, _, window, cx| {
                                this.set_download_limit_unit(SpeedUnit::Mbps, window, cx);
                            }),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::ink_3())
                                .child(tr!("常用", "常用", "Presets")),
                        )
                        .children(COMMON_LIMITS_MB.into_iter().map(|mb| {
                            widgets::chip(
                                ("limit-preset", mb as usize),
                                format!("{mb} MB/s"),
                                current_mb == Some(mb),
                                Toward::Right,
                                cx.listener(move |this, _, window, cx| {
                                    this.pick_common_download_limit(mb, window, cx);
                                }),
                            )
                        })),
                )
        });
        row(
            tr!("全局限速", "全域限速", "Global speed limit"),
            Some(tr!(
                "所有下载任务（含 BT）合计，改动立即生效；直播录制不受总限速",
                "所有下載任務（含 BT）合計，更改立即生效；直播錄製不受總限速",
                "Shared across all downloads including BT. Changes apply immediately. Live recording is excluded."
            )),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(mode_chips)
                .children(editor)
                .children(self.queue.limit_error.clone().map(widgets::error_text)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::SpeedUnit;

    #[test]
    fn converting_speed_unit_preserves_byte_rate() {
        assert_eq!(
            SpeedUnit::convert("8", SpeedUnit::Mbps, SpeedUnit::Kbps).as_deref(),
            Some("8000")
        );
        assert_eq!(
            SpeedUnit::convert("1.5", SpeedUnit::Mbps, SpeedUnit::Kbps).as_deref(),
            Some("1500")
        );
        assert_eq!(
            SpeedUnit::convert("8000", SpeedUnit::Kbps, SpeedUnit::Mbps).as_deref(),
            Some("8")
        );
        assert_eq!(
            SpeedUnit::convert("500", SpeedUnit::Kbps, SpeedUnit::Mbps).as_deref(),
            Some("0.5")
        );
        assert_eq!(
            SpeedUnit::convert("0.4", SpeedUnit::Kbps, SpeedUnit::Mbps).as_deref(),
            Some("0.0004")
        );
        assert_eq!(
            SpeedUnit::convert("0.0001", SpeedUnit::Kbps, SpeedUnit::Mbps),
            None
        );
        assert_eq!(
            SpeedUnit::convert("", SpeedUnit::Mbps, SpeedUnit::Kbps),
            None
        );
    }
}
