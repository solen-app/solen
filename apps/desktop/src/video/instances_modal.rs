//! 片源管理与真多行批量导入台（影视片源与磁力源 100% 同构复用）。
//!
//! 严格对齐定稿 `shots/10-sources-multiline-batch-import-1440.png`：
//! - 100% 书面产品语汇（片源管理、影视片源、磁力源、全部测速、导入可用片源），零工程黑话；
//! - 使用真正的 `gpui_kit` 多行 `Textarea`（高 `132px` 等宽排字）承载批量地址或 JSON 清单；
//! - 已添加片源带「浏览此源」、真实测速毫秒标签（未测速显示 `就绪`，过滤假 `0 ms`）与现代圆角拨动开关；
//! - 单条手动添加表单 100% 按选中连接器声明的 `instances.fields` 动态渲染控件。

use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    px,
};
use solen_app::plugin::UiField;
use solen_app::{BatchImportItemStatus, InstanceContractKind, PluginInfo, PluginInstance};

use super::{VideoEvent, VideoState, unix_now_ms};
use crate::i18n;
use crate::theme;
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Size};

impl VideoState {
    pub fn render_instances_modal(
        &mut self,
        width: f32,
        height: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.modal.open {
            return None;
        }
        self.sync_single_form_fields(window, cx);

        let tab = self.modal.tab;
        let plugins = self.contract_plugins(tab, cx);
        let selected_pid = self.modal.selected_plugin_id.clone();
        let active_plugin_name = selected_pid
            .as_deref()
            .and_then(|pid| plugins.iter().find(|p| p.id == pid))
            .map(|p| i18n::plugin(&p.name, &p.name_i18n).to_owned());

        let video_count = self.video_instances.len();
        let torrent_count = self.torrent_instances.len();
        let current_list: Vec<PluginInstance> = match tab {
            InstanceContractKind::Video => self.video_instances.clone(),
            InstanceContractKind::Torrent => self.torrent_instances.clone(),
        };
        let now_ms = unix_now_ms();
        let modal_w = (width - 64.).clamp(540., 760.);
        let modal_h = (height - 72.).clamp(460., 720.);

        let plugin_selector_row = (plugins.len() > 1).then(|| {
            let chips: Vec<AnyElement> = plugins
                .iter()
                .map(|p: &PluginInfo| {
                    let on = selected_pid.as_deref() == Some(p.id.as_str());
                    let pid = p.id.clone();
                    let pname = i18n::plugin(&p.name, &p.name_i18n).to_owned();
                    div()
                        .id(SharedString::from(format!("vid-modal-plug-{pid}")))
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(px(7.))
                        .border_1()
                        .border_color(if on {
                            theme::alpha(theme::accent(), 0.5)
                        } else {
                            theme::rule()
                        })
                        .bg(if on {
                            theme::alpha(theme::accent(), 0.14)
                        } else {
                            theme::wash()
                        })
                        .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .text_color(if on { theme::ink() } else { theme::ink_2() })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_modal_plugin(pid.clone(), cx);
                        }))
                        .child(pname)
                        .into_any_element()
                })
                .collect();
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::ink_3())
                        .child(tr!("连接插件：", "連接外掛：", "Connector:")),
                )
                .children(chips)
        });

        let no_plugin_banner = plugins.is_empty().then(|| {
            div()
                .p(px(14.))
                .rounded(px(CONTROL_RADIUS + 2.))
                .border_1()
                .border_color(theme::alpha(theme::warn(), 0.42))
                .bg(theme::alpha(theme::warn(), 0.08))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::ink())
                                .child(if tab == InstanceContractKind::Video {
                                    tr!(
                                        "尚未安装影视连接插件",
                                        "尚未安裝影視連接外掛",
                                        "No video connector plugin installed"
                                    )
                                } else {
                                    tr!(
                                        "尚未安装磁力连接插件",
                                        "尚未安裝磁力連接外掛",
                                        "No magnet connector plugin installed"
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .child(tr!(
                                    "请先在插件市场安装并启用对应的连接插件，再回来导入你的片源地址。",
                                    "請先在外掛市場安裝並啟用對應的連接外掛，再回來匯入你的片源位址。",
                                    "Install and enable a connector plugin from the Plugin Market first, then return to import your sources."
                                )),
                        ),
                )
                .child(
                    Button::new(
                        "vid-modal-go-plugins",
                        tr!("前往插件市场", "前往外掛市場", "Plugin Market"),
                        Kind::Primary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_instances_modal(cx);
                        cx.emit(VideoEvent::OpenPlugins);
                    })),
                )
        });

        let saved_rows = self.render_saved_sources_section(&current_list, tab, now_ms, cx);
        let batch_section = (!plugins.is_empty()).then(|| self.render_batch_import_section(cx));
        let single_section = (!plugins.is_empty()).then(|| self.render_single_add_section(cx));

        let card = div()
            .id("vid-instances-modal-card")
            .occlude()
            .w(px(modal_w))
            .h(px(modal_h))
            .rounded(px(CONTAINER_RADIUS + 4.))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::alpha(theme::bg(), 0.98))
            .shadow_lg()
            .flex()
            .flex_col()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            // 顶部标题与测速/关闭栏
            .child(
                div()
                    .flex_none()
                    .px(px(22.))
                    .py(px(16.))
                    .border_b_1()
                    .border_color(theme::rule())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .text_size(px(16.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink())
                                    .child(tr!(
                                        "片源管理与批量导入",
                                        "片源管理與批次匯入",
                                        "Manage & Import Sources"
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme::ink_3())
                                    .child(tr!(
                                        "管理你的影视片源与磁力源，支持一次性粘贴多行地址并发测速去重",
                                        "管理你的影視片源與磁力源，支援一次性貼上多行位址並行測速去重",
                                        "Manage video and magnet sources with multi-line paste, concurrent speed checks, and deduplication"
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                Button::new(
                                    "vid-modal-probe-all",
                                    if self.modal.probing_all {
                                        tr!("测速中…", "測速中…", "Testing…")
                                    } else {
                                        tr!("全部测速", "全部測速", "Test all")
                                    },
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .disabled(self.modal.probing_all)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.probe_all_instances(cx);
                                })),
                            )
                            .child(
                                div()
                                    .id("vid-modal-close")
                                    .w(px(28.))
                                    .h(px(28.))
                                    .rounded(px(8.))
                                    .border_1()
                                    .border_color(theme::rule())
                                    .bg(theme::wash())
                                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(13.))
                                    .text_color(theme::ink_2())
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.close_instances_modal(cx);
                                    }))
                                    .child("✕"),
                            ),
                    ),
            )
            // 页签切换条（影视片源 / 磁力源 + 右侧连接器标识）
            .child(
                div()
                    .flex_none()
                    .px(px(22.))
                    .py(px(11.))
                    .border_b_1()
                    .border_color(theme::rule())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(self.render_modal_tab_pill(
                                "vid-tab-video",
                                tr_format!(
                                    "影视片源 ({video_count})",
                                    "影視片源 ({video_count})",
                                    "Video sources ({video_count})"
                                ),
                                tab == InstanceContractKind::Video,
                                InstanceContractKind::Video,
                                cx,
                            ))
                            .child(self.render_modal_tab_pill(
                                "vid-tab-torrent",
                                tr_format!(
                                    "磁力源 ({torrent_count})",
                                    "磁力源 ({torrent_count})",
                                    "Magnet sources ({torrent_count})"
                                ),
                                tab == InstanceContractKind::Torrent,
                                InstanceContractKind::Torrent,
                                cx,
                            )),
                    )
                    .when_some(active_plugin_name, |row, pname| {
                        row.child(div().text_size(px(12.)).text_color(theme::ink_3()).child(
                            tr_format!("连接器：{pname}", "連接器：{pname}", "Connector: {pname}"),
                        ))
                    }),
            )
            // 主滚动内容区
            .child(
                div()
                    .id("vid-modal-body-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .px(px(22.))
                    .py(px(16.))
                    .flex()
                    .flex_col()
                    .gap(px(16.))
                    .children(plugin_selector_row)
                    .children(no_plugin_banner)
                    .when_some(self.modal.probe_feedback.clone(), |col, fb| {
                        col.child(
                            div()
                                .px(px(12.))
                                .py(px(8.))
                                .rounded(px(CONTROL_RADIUS))
                                .border_1()
                                .border_color(theme::alpha(theme::accent(), 0.35))
                                .bg(theme::alpha(theme::accent(), 0.08))
                                .text_size(px(12.2))
                                .text_color(theme::ink())
                                .child(fb),
                        )
                    })
                    .children(saved_rows)
                    .children(batch_section)
                    .children(single_section),
            );

        Some(
            div()
                .id("vid-instances-modal-backdrop")
                .occlude()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .bg(theme::alpha(theme::moon(), 0.72))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.close_instances_modal(cx);
                    }),
                )
                .child(card)
                .into_any_element(),
        )
    }

    fn render_modal_tab_pill(
        &self,
        id: &'static str,
        label: String,
        active: bool,
        target: InstanceContractKind,
        cx: &Context<Self>,
    ) -> AnyElement {
        div()
            .id(id)
            .h(px(32.))
            .px(px(14.))
            .rounded(px(9.))
            .border_1()
            .border_color(if active {
                theme::alpha(theme::accent(), 0.5)
            } else {
                theme::rule()
            })
            .bg(if active {
                theme::alpha(theme::accent(), 0.14)
            } else {
                theme::wash()
            })
            .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
            .flex()
            .items_center()
            .text_size(px(13.))
            .font_weight(if active {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .text_color(if active { theme::ink() } else { theme::ink_2() })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.switch_modal_tab(target, cx);
            }))
            .child(label)
            .into_any_element()
    }

    /// 渲染已添加片源列表（含真实测速、浏览此源、现代圆角拨动开关 Toggle Switch）。
    fn render_saved_sources_section(
        &self,
        list: &[PluginInstance],
        tab: InstanceContractKind,
        now_ms: i64,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if list.is_empty() {
            return None;
        }
        let section_title = if tab == InstanceContractKind::Video {
            tr!(
                "已添加的影视片源",
                "已新增的影視片源",
                "Configured video sources"
            )
        } else {
            tr!(
                "已添加的磁力源",
                "已新增的磁力源",
                "Configured magnet sources"
            )
        };

        let rows: Vec<AnyElement> = list
            .iter()
            .map(|inst| {
                let id_toggle = inst.id.clone();
                let id_browse = inst.id.clone();
                let id_reset = inst.id.clone();
                let id_del = inst.id.clone();
                let enabled = inst.enabled;
                let circuit = inst.is_circuit_open(now_ms);
                let unhealthy = circuit || inst.consecutive_failures > 0;
                let dot_color = if !enabled {
                    theme::alpha(theme::ink(), 0.24)
                } else if unhealthy {
                    theme::warn()
                } else if inst.last_latency_ms.is_some_and(|m| m > 0) {
                    gpui_kit::rgb(0x4AE3A7).into()
                } else {
                    theme::ink_3()
                };
                // 严格三态呈现：避免已连续失败的源在 60s 冷却结束后伪装成健康就绪
                let latency_badge = if !enabled {
                    tr!("已停用", "已停用", "Paused").to_owned()
                } else if circuit {
                    tr!("连接超时 · 冷却中", "連線逾時 · 冷卻中", "Cooldown").to_owned()
                } else if inst.consecutive_failures > 0 {
                    tr_format!(
                        "连接异常 ({})",
                        "連線異常 ({})",
                        "Failed ({})",
                        inst.consecutive_failures
                    )
                } else if let Some(ms) = inst.last_latency_ms.filter(|&m| m > 0) {
                    format!("{ms} ms")
                } else {
                    tr!("未探测", "未探測", "Untested").to_owned()
                };
                let url_display = inst
                    .display_url()
                    .unwrap_or_else(|| tr!("已配置地址", "已設定位址", "Configured").to_owned());

                // 现代圆角拨动开关（Toggle Switch）
                let switch_btn = div()
                    .id(SharedString::from(format!("vid-inst-switch-{}", inst.id)))
                    .w(px(36.))
                    .h(px(20.))
                    .px(px(2.))
                    .rounded_full()
                    .border_1()
                    .border_color(if enabled {
                        theme::alpha(theme::accent(), 0.6)
                    } else {
                        theme::outline()
                    })
                    .bg(if enabled {
                        theme::alpha(theme::accent(), 0.28)
                    } else {
                        theme::sunken()
                    })
                    .flex()
                    .items_center()
                    .when(enabled, |s| s.justify_end())
                    .when(!enabled, |s| s.justify_start())
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_instance_enabled(id_toggle.clone(), !enabled, cx);
                    }))
                    .child(div().size(px(14.)).rounded_full().bg(if enabled {
                        theme::accent()
                    } else {
                        theme::ink_3()
                    }));

                div()
                    .px(px(14.))
                    .py(px(11.))
                    .rounded(px(CONTROL_RADIUS + 2.))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::wash())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(widgets::dot(dot_color, 7.))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if enabled {
                                                theme::ink()
                                            } else {
                                                theme::ink_3()
                                            })
                                            .child(inst.name.clone()),
                                    )
                                    .when(inst.is_adult, |row| {
                                        row.child(
                                            widgets::mono(div())
                                                .flex_none()
                                                .px(px(5.))
                                                .py(px(1.))
                                                .rounded(px(4.))
                                                .border_1()
                                                .border_color(theme::alpha(
                                                    gpui_kit::rgb(0xE87A8D).into(),
                                                    0.38,
                                                ))
                                                .bg(theme::alpha(
                                                    gpui_kit::rgb(0xE87A8D).into(),
                                                    0.12,
                                                ))
                                                .text_size(px(10.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(gpui_kit::rgb(0xE87A8D))
                                                .child("18+"),
                                        )
                                    })
                                    .child(
                                        widgets::mono(div())
                                            .text_size(px(11.5))
                                            .text_color(if enabled && unhealthy {
                                                theme::warn()
                                            } else if enabled
                                                && inst.last_latency_ms.is_some_and(|m| m > 0)
                                            {
                                                gpui_kit::rgb(0x4AE3A7).into()
                                            } else {
                                                theme::ink_3()
                                            })
                                            .child(latency_badge),
                                    ),
                            )
                            .child(
                                widgets::mono(div())
                                    .truncate()
                                    .text_size(px(11.5))
                                    .text_color(theme::ink_3())
                                    .child(url_display),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .when(tab == InstanceContractKind::Video && enabled, |row| {
                                row.child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "vid-inst-browse-{}",
                                            inst.id
                                        )))
                                        .h(px(26.))
                                        .px(px(9.))
                                        .rounded(px(7.))
                                        .border_1()
                                        .border_color(theme::rule())
                                        .bg(theme::wash())
                                        .hover(|s| {
                                            s.border_color(theme::alpha(theme::accent(), 0.45))
                                                .text_color(theme::ink())
                                        })
                                        .flex()
                                        .items_center()
                                        .text_size(px(11.8))
                                        .text_color(theme::ink_2())
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.close_instances_modal(cx);
                                            this.select_source(Some(id_browse.clone()), cx);
                                        }))
                                        .child(tr!("浏览此源", "瀏覽此源", "Browse")),
                                )
                            })
                            .when(enabled && unhealthy, |row| {
                                row.child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "vid-inst-reset-{}",
                                            inst.id
                                        )))
                                        .h(px(26.))
                                        .px(px(9.))
                                        .rounded(px(7.))
                                        .border_1()
                                        .border_color(theme::alpha(theme::warn(), 0.45))
                                        .bg(theme::alpha(theme::warn(), 0.1))
                                        .flex()
                                        .items_center()
                                        .text_size(px(11.8))
                                        .text_color(theme::warn())
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.reset_instance_circuit(id_reset.clone(), cx);
                                        }))
                                        .child(tr!("重试连接", "重試連線", "Retry")),
                                )
                            })
                            .child(switch_btn)
                            .child(
                                div()
                                    .id(SharedString::from(format!("vid-inst-del-{}", inst.id)))
                                    .w(px(26.))
                                    .h(px(26.))
                                    .rounded(px(7.))
                                    .hover(|s| {
                                        s.bg(theme::alpha(theme::danger(), 0.14))
                                            .text_color(theme::danger())
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(12.5))
                                    .text_color(theme::ink_3())
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.delete_instance(id_del.clone(), cx);
                                    }))
                                    .child("✕"),
                            ),
                    )
                    .into_any_element()
            })
            .collect();

        let unhealthy_enabled_cnt = list
            .iter()
            .filter(|i| i.enabled && (i.is_circuit_open(now_ms) || i.consecutive_failures > 0))
            .count();

        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::ink_2())
                                .child(section_title),
                        )
                        .when(unhealthy_enabled_cnt > 0, |row| {
                            row.child(
                                div()
                                    .id("vid-inst-disable-unhealthy")
                                    .h(px(24.))
                                    .px(px(9.))
                                    .rounded(px(7.))
                                    .border_1()
                                    .border_color(theme::alpha(theme::warn(), 0.42))
                                    .bg(theme::alpha(theme::warn(), 0.10))
                                    .hover(|s| s.bg(theme::alpha(theme::warn(), 0.18)))
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.4))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::warn())
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.disable_unhealthy_instances(tab, cx);
                                    }))
                                    .child(tr_format!(
                                        "一键停用失效源 ({unhealthy_enabled_cnt})",
                                        "一鍵停用失效源 ({unhealthy_enabled_cnt})",
                                        "Disable {unhealthy_enabled_cnt} failing"
                                    )),
                            )
                        }),
                )
                .children(rows)
                .into_any_element(),
        )
    }

    /// 渲染真多行 `Textarea` 批量导入与并发测速预览区。
    fn render_batch_import_section(&self, cx: &Context<Self>) -> AnyElement {
        let preview_block = self.modal.batch_preview.as_ref().map(|prev| {
            let rows: Vec<AnyElement> = prev
                .items
                .iter()
                .map(|item| {
                    let (icon, title, right_text, tone) = match &item.status {
                        BatchImportItemStatus::Ok { name, latency_ms } => (
                            "✓",
                            name.clone(),
                            if *latency_ms > 0 {
                                tr_format!(
                                    "{latency_ms} ms · 可用",
                                    "{latency_ms} ms · 可用",
                                    "{latency_ms} ms · Ready"
                                )
                            } else {
                                tr!("可用", "可用", "Ready").to_owned()
                            },
                            gpui_kit::rgb(0x4AE3A7).into(),
                        ),
                        BatchImportItemStatus::Duplicate { existing_name } => (
                            "↺",
                            existing_name.clone(),
                            tr!(
                                "与已有片源地址重复，已自动跳过",
                                "與已有片源位址重複，已自動略過",
                                "Duplicate address, skipped"
                            )
                            .to_owned(),
                            theme::ink_3(),
                        ),
                        BatchImportItemStatus::Failed { reason } => {
                            ("✕", item.raw_input.clone(), reason.clone(), theme::warn())
                        }
                    };
                    div()
                        .px(px(12.))
                        .py(px(9.))
                        .rounded(px(CONTROL_RADIUS))
                        .border_1()
                        .border_color(theme::rule())
                        .bg(theme::sunken())
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(tone)
                                                .child(icon),
                                        )
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(12.8))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme::ink())
                                                .child(title),
                                        ),
                                )
                                .child(
                                    widgets::mono(div())
                                        .truncate()
                                        .text_size(px(11.2))
                                        .text_color(theme::ink_3())
                                        .child(item.raw_input.clone()),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .max_w(px(220.))
                                .truncate()
                                .text_size(px(11.8))
                                .text_color(tone)
                                .child(right_text),
                        )
                        .into_any_element()
                })
                .collect();

            div().flex().flex_col().gap(px(6.)).children(rows)
        });

        let ok_count = self.modal.batch_preview.as_ref().map_or(0, |p| p.ok_count);

        div()
            .p(px(15.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(13.2))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .child(tr!(
                                "批量粘贴片源地址（支持多行地址或 JSON 订阅清单）",
                                "批次貼上片源位址（支援多行位址或 JSON 訂閱清單）",
                                "Batch Paste Source URLs (Multi-line or JSON List)"
                            )),
                    ),
            )
            // 真正的多行 Textarea（高 132px，等宽排字）
            .child(
                widgets::mono(div())
                    .w_full()
                    .rounded(px(CONTROL_RADIUS + 2.))
                    .border_1()
                    .border_color(theme::outline())
                    .bg(theme::sunken())
                    .px(px(10.))
                    .py(px(8.))
                    .text_size(px(12.2))
                    .child(
                        Textarea::new(&self.modal.batch_input)
                            .appearance(false)
                            .h(px(132.)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(11.8))
                            .text_color(theme::ink_3())
                            .child(tr!(
                                "自动并发测速、去重并跳过失效地址",
                                "自動並行測速、去重並略過失效位址",
                                "Concurrently tests availability, deduplicates, and skips unreachable addresses"
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                Button::new(
                                    "vid-batch-probe-btn",
                                    if self.modal.batch_probing {
                                        tr!("测速中…", "測速中…", "Testing…")
                                    } else {
                                        tr!("测速并预览", "測速並預覽", "Test & preview")
                                    },
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .disabled(self.modal.batch_probing)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.run_batch_import_preview(cx);
                                })),
                            )
                            .when(ok_count > 0, |row| {
                                row.child(
                                    Button::new(
                                        "vid-batch-commit-btn",
                                        tr_format!(
                                            "导入 {ok_count} 个可用片源",
                                            "匯入 {ok_count} 個可用片源",
                                            "Import {ok_count} source(s)"
                                        ),
                                        Kind::Primary,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm_batch_import(window, cx);
                                    })),
                                )
                            }),
                    ),
            )
            .when_some(self.modal.batch_error.clone(), |box_el, err| {
                box_el.child(widgets::error_text(err).text_size(px(12.)))
            })
            .children(preview_block)
            .into_any_element()
    }

    /// 渲染按插件 `instances.fields` 动态生成的单条手动添加折叠表单。
    fn render_single_add_section(&self, cx: &Context<Self>) -> AnyElement {
        let open = self.modal.single_open;
        let fields = self
            .selected_modal_spec(cx)
            .map(|s| s.fields)
            .unwrap_or_default();

        let form_body = open.then(|| {
            let mut field_rows: Vec<AnyElement> = Vec::new();
            if fields.is_empty() {
                for (key, label) in [
                    ("api", tr!("接口地址", "介面位址", "API Endpoint URL")),
                    (
                        "name",
                        tr!(
                            "片源名称（可选）",
                            "片源名稱（可選）",
                            "Source name (optional)"
                        ),
                    ),
                ] {
                    if let Some(input) = self.modal.single_text_inputs.get(key) {
                        field_rows.push(render_dynamic_text_field(label.to_owned(), input));
                    }
                }
            } else {
                for field in &fields {
                    match field {
                        UiField::Text {
                            key,
                            label,
                            label_i18n,
                            ..
                        }
                        | UiField::Password {
                            key,
                            label,
                            label_i18n,
                            ..
                        } => {
                            if let Some(input) = self.modal.single_text_inputs.get(key) {
                                let text_label = i18n::plugin(label, label_i18n).to_owned();
                                field_rows.push(render_dynamic_text_field(text_label, input));
                            }
                        }
                        UiField::Bool {
                            key,
                            label,
                            label_i18n,
                            ..
                        } => {
                            let val = self
                                .modal
                                .single_toggle_values
                                .get(key)
                                .copied()
                                .unwrap_or(false);
                            let key_click = key.clone();
                            let text_label = i18n::plugin(label, label_i18n).to_owned();
                            field_rows.push(
                                div()
                                    .id(SharedString::from(format!("vid-single-toggle-{key}")))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(10.))
                                    .py(px(4.))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let next = !this
                                            .modal
                                            .single_toggle_values
                                            .get(&key_click)
                                            .copied()
                                            .unwrap_or(false);
                                        this.modal
                                            .single_toggle_values
                                            .insert(key_click.clone(), next);
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(theme::ink_2())
                                            .child(text_label),
                                    )
                                    .child(
                                        div()
                                            .w(px(34.))
                                            .h(px(18.))
                                            .px(px(2.))
                                            .rounded_full()
                                            .border_1()
                                            .border_color(if val {
                                                theme::alpha(theme::accent(), 0.6)
                                            } else {
                                                theme::outline()
                                            })
                                            .bg(if val {
                                                theme::alpha(theme::accent(), 0.28)
                                            } else {
                                                theme::sunken()
                                            })
                                            .flex()
                                            .items_center()
                                            .when(val, |s| s.justify_end())
                                            .when(!val, |s| s.justify_start())
                                            .child(div().size(px(12.)).rounded_full().bg(if val {
                                                theme::accent()
                                            } else {
                                                theme::ink_3()
                                            })),
                                    )
                                    .into_any_element(),
                            );
                        }
                        _ => {}
                    }
                }
            }

            div()
                .pt(px(10.))
                .border_t_1()
                .border_color(theme::rule())
                .flex()
                .flex_col()
                .gap(px(10.))
                .children(field_rows)
                .when_some(self.modal.single_error.clone(), |col, err| {
                    col.child(widgets::error_text(err).text_size(px(12.)))
                })
                .child(
                    div().flex().justify_end().child(
                        Button::new(
                            "vid-single-save-btn",
                            tr!("添加片源", "新增片源", "Add source"),
                            Kind::Primary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.submit_single_instance(window, cx);
                        })),
                    ),
                )
        });

        div()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .id("vid-single-toggle-header")
                    .flex()
                    .items_center()
                    .justify_between()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.modal.single_open = !this.modal.single_open;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink_2())
                            .child(tr!(
                                "+ 手动添加单条片源（含令牌/密钥字段）",
                                "+ 手動新增單條片源（含權杖/金鑰欄位）",
                                "+ Add single source manually (with token / key)"
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::ink_3())
                            .child(if open { "▴" } else { "▾" }),
                    ),
            )
            .children(form_body)
            .into_any_element()
    }
}

fn render_dynamic_text_field(
    label: String,
    input: &gpui_kit::Entity<gpui_kit::component::input::InputState>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .text_size(px(12.))
                .text_color(theme::ink_2())
                .child(label),
        )
        .child(
            div()
                .h(px(34.))
                .px(px(10.))
                .rounded(px(CONTROL_RADIUS))
                .border_1()
                .border_color(theme::outline())
                .bg(theme::sunken())
                .flex()
                .items_center()
                .text_size(px(12.5))
                .child(Input::new(input).appearance(false)),
        )
        .into_any_element()
}
