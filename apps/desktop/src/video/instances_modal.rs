//! 百源友好片源管理与批量导入台（影视片源与磁力源 100% 同构复用）。
//!
//! 信息架构：
//! - 顶部固定操作栏：无论已添加 0 个还是 100+ 片源，右上角主按钮 `+ 添加片源` 永远 0 滚动一键直达导入/新增；
//! - 列表视图与导入视图完全解耦：列表页固定顶部搜索框 + `[全部 | 在线 | 异常 | 已停用]` 状态筛选 + 一键停用失效源，
//!   点击 `+ 添加片源` 直接切换至整屏宽敞的 `[批量粘贴导入 | 手动添加单条]` 工作台，添加后自动返回列表；
//! - 单条手动添加表单 100% 按选中连接器声明的 `instances.fields` 动态渲染控件。

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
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

use super::{InstancesModalView, InstancesStatusFilter, VideoEvent, VideoState, unix_now_ms};
use crate::i18n;
use crate::theme;
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Size};

#[derive(Clone, Copy)]
struct SourceListCounts {
    total: usize,
    online: usize,
    unhealthy: usize,
    disabled: usize,
}

fn compute_counts(list: &[PluginInstance], now_ms: i64) -> SourceListCounts {
    let mut online = 0usize;
    let mut unhealthy = 0usize;
    let mut disabled = 0usize;
    for inst in list {
        if !inst.enabled {
            disabled += 1;
        } else if inst.is_circuit_open(now_ms) || inst.consecutive_failures > 0 {
            unhealthy += 1;
        } else if inst.last_latency_ms.is_some_and(|m| m > 0) {
            online += 1;
        }
    }
    SourceListCounts {
        total: list.len(),
        online,
        unhealthy,
        disabled,
    }
}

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
        let view = self.modal.view;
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
        let counts = compute_counts(&current_list, now_ms);
        let modal_w = (width - 64.).clamp(580., 840.);
        let modal_h = (height - 64.).clamp(480., 760.);

        let header = self.render_modal_header(
            counts.total,
            !plugins.is_empty(),
            self.has_contract_presets(tab, cx),
            cx,
        );
        let tab_bar =
            self.render_modal_tab_bar(tab, video_count, torrent_count, active_plugin_name, cx);

        // 固定二级工具条（永不随 100+ 片源列表滚动消失）
        let sub_toolbar: Option<AnyElement> = match view {
            InstancesModalView::List if !current_list.is_empty() => {
                Some(self.render_list_filter_toolbar(tab, counts, cx))
            }
            InstancesModalView::AddBatch | InstancesModalView::AddSingle if !plugins.is_empty() => {
                Some(self.render_add_mode_toolbar(view, &plugins, selected_pid.as_deref(), cx))
            }
            _ => None,
        };

        let no_plugin_banner = plugins
            .is_empty()
            .then(|| self.render_no_plugin_banner(tab, cx));
        let main_body: Option<AnyElement> =
            if plugins.is_empty() && view != InstancesModalView::List {
                None
            } else {
                match view {
                    InstancesModalView::List => Some(self.render_saved_sources_list(
                        &current_list,
                        tab,
                        now_ms,
                        !plugins.is_empty(),
                        cx,
                    )),
                    InstancesModalView::AddBatch => Some(self.render_batch_import_section(cx)),
                    InstancesModalView::AddSingle => Some(self.render_single_add_section(cx)),
                }
            };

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
            .child(header)
            .child(tab_bar)
            .children(sub_toolbar)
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
                    .gap(px(12.))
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
                    .children(main_body),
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

    /// 固定顶栏：无论片源数量多少，右上角主按钮 `+ 添加片源` / `‹ 返回列表` 始终 0 滚动直达。
    fn render_modal_header(
        &self,
        current_count: usize,
        has_plugin: bool,
        has_presets: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let view = self.modal.view;
        let video_count = self.video_instances.len();
        let torrent_count = self.torrent_instances.len();
        let title = match view {
            InstancesModalView::List => tr!("片源管理", "片源管理", "Sources"),
            InstancesModalView::AddBatch | InstancesModalView::AddSingle => {
                tr!("添加片源", "新增片源", "Add Sources")
            }
        };
        let is_list = view == InstancesModalView::List;

        div()
            .flex_none()
            .px(px(22.))
            .py(px(14.))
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
                    .items_baseline()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(16.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .child(title),
                    )
                    .child(
                        widgets::mono(div())
                            .text_size(px(11.8))
                            .text_color(theme::ink_3())
                            .child(tr_format!(
                                "影视 {video_count} · 磁力 {torrent_count}",
                                "影視 {video_count} · 磁力 {torrent_count}",
                                "{video_count} video · {torrent_count} magnet"
                            )),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .when(has_presets && (is_list || current_count == 0), |row| {
                        row.child(
                            Button::new(
                                "vid-modal-restore-presets",
                                tr!("恢复默认源", "恢復預設源", "Restore defaults"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.restore_default_instances(cx);
                            })),
                        )
                    })
                    .when(is_list && current_count > 0, |row| {
                        row.child(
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
                    })
                    .when(is_list && has_plugin, |row| {
                        row.child(
                            Button::new(
                                "vid-modal-open-add",
                                tr!("+ 添加片源", "+ 新增片源", "+ Add sources"),
                                Kind::Primary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_modal_view(InstancesModalView::AddBatch, cx);
                            })),
                        )
                    })
                    .when(!is_list && current_count > 0, |row| {
                        row.child(
                            Button::new(
                                "vid-modal-back-list",
                                tr_format!(
                                    "‹ 返回列表 ({current_count})",
                                    "‹ 返回列表 ({current_count})",
                                    "‹ Back to list ({current_count})"
                                ),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_modal_view(InstancesModalView::List, cx);
                            })),
                        )
                    })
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
            )
            .into_any_element()
    }

    /// 固定页签栏（影视片源 / 磁力源 + 右侧连接器安全截断展示）。
    fn render_modal_tab_bar(
        &self,
        tab: InstanceContractKind,
        video_count: usize,
        torrent_count: usize,
        active_plugin_name: Option<String>,
        cx: &Context<Self>,
    ) -> AnyElement {
        div()
            .flex_none()
            .px(px(22.))
            .py(px(10.))
            .border_b_1()
            .border_color(theme::rule())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(self.render_modal_tab_pill(
                        "vid-tab-video",
                        tr_format!(
                            "影视片源 ({video_count})",
                            "影視片源 ({video_count})",
                            "Video ({video_count})"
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
                            "Magnet ({torrent_count})"
                        ),
                        tab == InstanceContractKind::Torrent,
                        InstanceContractKind::Torrent,
                        cx,
                    )),
            )
            .when_some(active_plugin_name, |row, pname| {
                row.child(
                    div().flex_1().min_w_0().flex().justify_end().child(
                        div()
                            .max_w(px(240.))
                            .truncate()
                            .text_size(px(12.))
                            .text_color(theme::ink_3())
                            .child(tr_format!(
                                "连接器：{pname}",
                                "連接器：{pname}",
                                "Connector: {pname}"
                            )),
                    ),
                )
            })
            .into_any_element()
    }

    /// 列表视图固定工具栏：实时搜索 + 状态筛选胶囊 + 按需一键停用失效源。
    fn render_list_filter_toolbar(
        &self,
        tab: InstanceContractKind,
        counts: SourceListCounts,
        cx: &Context<Self>,
    ) -> AnyElement {
        let has_q = !self.modal.filter_query.is_empty();
        let active_flt = self.modal.status_filter;

        div()
            .flex_none()
            .px(px(22.))
            .py(px(10.))
            .border_b_1()
            .border_color(theme::rule())
            .bg(theme::alpha(theme::sunken(), 0.45))
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(180.))
                    .max_w(px(280.))
                    .h(px(30.))
                    .px(px(9.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if has_q {
                        theme::alpha(theme::accent(), 0.48)
                    } else {
                        theme::outline()
                    })
                    .bg(theme::sunken())
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        Icon::new(IconName::Search)
                            .size(px(13.))
                            .text_color(theme::ink_3()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.2))
                            .child(Input::new(&self.modal.filter_input).appearance(false)),
                    )
                    .when(has_q, |box_el| {
                        box_el.child(
                            div()
                                .id("vid-modal-filter-clear")
                                .flex_none()
                                .w(px(18.))
                                .h(px(18.))
                                .rounded_full()
                                .bg(theme::wash())
                                .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(10.))
                                .text_color(theme::ink_2())
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.clear_modal_filter_query(window, cx);
                                }))
                                .child("✕"),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .child(self.render_status_filter_chip(
                        "vid-mflt-all",
                        tr_format!("全部 ({})", "全部 ({})", "All ({})", counts.total),
                        active_flt == InstancesStatusFilter::All,
                        InstancesStatusFilter::All,
                        false,
                        cx,
                    ))
                    .when(counts.online > 0, |row| {
                        row.child(self.render_status_filter_chip(
                            "vid-mflt-online",
                            tr_format!("在线 ({})", "線上 ({})", "Online ({})", counts.online),
                            active_flt == InstancesStatusFilter::Online,
                            InstancesStatusFilter::Online,
                            false,
                            cx,
                        ))
                    })
                    .when(counts.unhealthy > 0, |row| {
                        row.child(self.render_status_filter_chip(
                            "vid-mflt-unhealthy",
                            tr_format!("异常 ({})", "異常 ({})", "Failing ({})", counts.unhealthy),
                            active_flt == InstancesStatusFilter::Unhealthy,
                            InstancesStatusFilter::Unhealthy,
                            true,
                            cx,
                        ))
                    })
                    .when(counts.disabled > 0, |row| {
                        row.child(self.render_status_filter_chip(
                            "vid-mflt-disabled",
                            tr_format!(
                                "已停用 ({})",
                                "已停用 ({})",
                                "Paused ({})",
                                counts.disabled
                            ),
                            active_flt == InstancesStatusFilter::Disabled,
                            InstancesStatusFilter::Disabled,
                            false,
                            cx,
                        ))
                    })
                    .when(counts.unhealthy > 0, |row| {
                        row.child(
                            div()
                                .id("vid-inst-disable-unhealthy")
                                .h(px(26.))
                                .px(px(9.))
                                .rounded(px(7.))
                                .border_1()
                                .border_color(theme::alpha(theme::warn(), 0.44))
                                .bg(theme::alpha(theme::warn(), 0.11))
                                .hover(|s| s.bg(theme::alpha(theme::warn(), 0.19)))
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
                                    "一键停用失效源 ({})",
                                    "一鍵停用失效源 ({})",
                                    "Disable {} failing",
                                    counts.unhealthy
                                )),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_status_filter_chip(
        &self,
        id: &'static str,
        label: String,
        active: bool,
        target: InstancesStatusFilter,
        warn_tone: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let tone = if warn_tone {
            theme::warn()
        } else {
            theme::accent()
        };
        div()
            .id(id)
            .h(px(26.))
            .px(px(9.))
            .rounded(px(7.))
            .border_1()
            .border_color(if active {
                theme::alpha(tone, 0.48)
            } else {
                theme::rule()
            })
            .bg(if active {
                theme::alpha(tone, 0.14)
            } else {
                theme::wash()
            })
            .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
            .flex()
            .items_center()
            .text_size(px(11.5))
            .font_weight(if active {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::NORMAL
            })
            .text_color(if active {
                tone
            } else if warn_tone {
                theme::warn()
            } else {
                theme::ink_2()
            })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_modal_status_filter(target, cx);
            }))
            .child(label)
            .into_any_element()
    }

    /// 添加片源视图固定切换条：`[批量粘贴导入 | 手动添加单条]` + 多连接器选择。
    fn render_add_mode_toolbar(
        &self,
        view: InstancesModalView,
        plugins: &[PluginInfo],
        selected_pid: Option<&str>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let plugin_chips = (plugins.len() > 1).then(|| {
            let chips: Vec<AnyElement> = plugins
                .iter()
                .map(|p| {
                    let on = selected_pid == Some(p.id.as_str());
                    let pid = p.id.clone();
                    let pname = i18n::plugin(&p.name, &p.name_i18n).to_owned();
                    div()
                        .id(SharedString::from(format!("vid-modal-plug-{pid}")))
                        .h(px(26.))
                        .px(px(9.))
                        .rounded(px(7.))
                        .border_1()
                        .border_color(if on {
                            theme::alpha(theme::accent(), 0.48)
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
                        .text_size(px(11.8))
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
                .children(chips)
        });

        div()
            .flex_none()
            .px(px(22.))
            .py(px(10.))
            .border_b_1()
            .border_color(theme::rule())
            .bg(theme::alpha(theme::sunken(), 0.45))
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(self.render_add_mode_pill(
                        "vid-add-mode-batch",
                        tr!("批量粘贴导入", "批次貼上匯入", "Batch paste"),
                        view == InstancesModalView::AddBatch,
                        InstancesModalView::AddBatch,
                        cx,
                    ))
                    .child(self.render_add_mode_pill(
                        "vid-add-mode-single",
                        tr!("手动添加单条", "手動新增單條", "Add single"),
                        view == InstancesModalView::AddSingle,
                        InstancesModalView::AddSingle,
                        cx,
                    )),
            )
            .children(plugin_chips)
            .into_any_element()
    }

    fn render_add_mode_pill(
        &self,
        id: &'static str,
        label: &'static str,
        active: bool,
        target: InstancesModalView,
        cx: &Context<Self>,
    ) -> AnyElement {
        div()
            .id(id)
            .h(px(28.))
            .px(px(12.))
            .rounded(px(8.))
            .border_1()
            .border_color(if active {
                theme::alpha(theme::accent(), 0.48)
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
            .text_size(px(12.2))
            .font_weight(if active {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .text_color(if active { theme::ink() } else { theme::ink_2() })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_modal_view(target, cx);
            }))
            .child(label)
            .into_any_element()
    }

    fn render_no_plugin_banner(&self, tab: InstanceContractKind, cx: &Context<Self>) -> AnyElement {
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
                                "请先在插件市场安装并启用对应的连接插件，再回来导入片源地址。",
                                "請先在外掛市場安裝並啟用對應的連接外掛，再回來匯入片源位址。",
                                "Install and enable a connector plugin from the Plugin Market first."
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
            .into_any_element()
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
            .h(px(30.))
            .px(px(13.))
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
            .text_size(px(12.8))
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

    /// 渲染已添加片源列表（支持 100+ 片源实时搜索、状态筛选、健康优先排序、三态标识与拨动开关）。
    fn render_saved_sources_list(
        &self,
        list: &[PluginInstance],
        tab: InstanceContractKind,
        now_ms: i64,
        has_plugin: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        if list.is_empty() {
            if !has_plugin {
                return div().into_any_element();
            }
            return div()
                .py(px(56.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::ink_2())
                        .child(if tab == InstanceContractKind::Video {
                            tr!(
                                "尚未添加任何影视片源",
                                "尚未新增任何影視片源",
                                "No video sources yet"
                            )
                        } else {
                            tr!(
                                "尚未添加任何磁力源",
                                "尚未新增任何磁力源",
                                "No magnet sources yet"
                            )
                        }),
                )
                .when(has_plugin, |col| {
                    col.child(
                        Button::new(
                            "vid-modal-empty-add",
                            tr!(
                                "+ 批量导入或添加片源",
                                "+ 批次匯入或新增片源",
                                "+ Add sources"
                            ),
                            Kind::Primary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_modal_view(InstancesModalView::AddBatch, cx);
                        })),
                    )
                })
                .into_any_element();
        }

        let needle = self.modal.filter_query.trim().to_lowercase();
        let flt = self.modal.status_filter;
        let mut filtered: Vec<&PluginInstance> = list
            .iter()
            .filter(|inst| {
                let circuit = inst.is_circuit_open(now_ms);
                let unhealthy = circuit || inst.consecutive_failures > 0;
                let status_ok = match flt {
                    InstancesStatusFilter::All => true,
                    InstancesStatusFilter::Online => {
                        inst.enabled && !unhealthy && inst.last_latency_ms.is_some_and(|m| m > 0)
                    }
                    InstancesStatusFilter::Unhealthy => inst.enabled && unhealthy,
                    InstancesStatusFilter::Disabled => !inst.enabled,
                };
                if !status_ok {
                    return false;
                }
                if needle.is_empty() {
                    return true;
                }
                inst.name.to_lowercase().contains(&needle)
                    || inst
                        .display_url()
                        .is_some_and(|u| u.to_lowercase().contains(&needle))
            })
            .collect();

        filtered.sort_by_key(|inst| {
            let circuit = inst.is_circuit_open(now_ms);
            let unhealthy = circuit || inst.consecutive_failures > 0;
            let bucket: u8 = if !inst.enabled {
                3
            } else if unhealthy {
                2
            } else if inst.last_latency_ms.is_some_and(|m| m > 0) {
                0
            } else {
                1
            };
            let lat = inst
                .last_latency_ms
                .filter(|&m| m > 0)
                .unwrap_or(i64::MAX / 2);
            (bucket, inst.is_adult, lat, inst.name.as_str())
        });

        if filtered.is_empty() {
            return div()
                .py(px(48.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(13.8))
                        .text_color(theme::ink_3())
                        .child(tr!(
                            "当前筛选条件下没有匹配的片源",
                            "目前篩選條件下沒有符合的片源",
                            "No sources match your current filter"
                        )),
                )
                .child(
                    Button::new(
                        "vid-modal-reset-list-filter",
                        tr!("显示全部片源", "顯示全部片源", "Show all sources"),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.modal.status_filter = InstancesStatusFilter::All;
                        this.clear_modal_filter_query(window, cx);
                    })),
                )
                .into_any_element();
        }

        let rows: Vec<AnyElement> = filtered
            .into_iter()
            .map(|inst| self.render_instance_row(inst, tab, now_ms, cx))
            .collect();

        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .children(rows)
            .into_any_element()
    }

    fn render_instance_row(
        &self,
        inst: &PluginInstance,
        tab: InstanceContractKind,
        now_ms: i64,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id_toggle = inst.id.clone();
        let id_adult = inst.id.clone();
        let id_browse = inst.id.clone();
        let id_reset = inst.id.clone();
        let id_del = inst.id.clone();
        let enabled = inst.enabled;
        let is_adult = inst.is_adult;
        let supports_adult = self.instance_supports_adult_flag(inst, cx);
        let rose: gpui_kit::Hsla = gpui_kit::rgb(0xE87A8D).into();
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
        let latency_badge = if !enabled {
            tr!("已停用", "已停用", "Paused").to_owned()
        } else if circuit {
            tr!("连接超时 · 冷却中", "連線逾時 · 冷卻中", "Cooldown").to_owned()
        } else if inst.consecutive_failures > 0 {
            tr_format!(
                "不可用 ({})",
                "無法使用 ({})",
                "Unavailable ({})",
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
            .py(px(10.))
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
                            .child(
                                widgets::mono(div())
                                    .flex_none()
                                    .text_size(px(11.5))
                                    .text_color(if enabled && unhealthy {
                                        theme::warn()
                                    } else if enabled && inst.last_latency_ms.is_some_and(|m| m > 0)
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
                            .text_size(px(11.4))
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
                                .id(SharedString::from(format!("vid-inst-browse-{}", inst.id)))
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
                    .when(supports_adult, |row| {
                        row.child(
                            widgets::mono(div())
                                .id(SharedString::from(format!("vid-inst-adult-{}", inst.id)))
                                .h(px(26.))
                                .px(px(8.))
                                .rounded(px(7.))
                                .border_1()
                                .border_color(if is_adult {
                                    theme::alpha(rose, 0.52)
                                } else {
                                    theme::rule()
                                })
                                .bg(if is_adult {
                                    theme::alpha(rose, 0.14)
                                } else {
                                    theme::wash()
                                })
                                .hover(|s| {
                                    s.border_color(theme::alpha(rose, 0.48))
                                        .text_color(if is_adult { rose } else { theme::ink() })
                                })
                                .flex()
                                .items_center()
                                .text_size(px(11.2))
                                .font_weight(if is_adult {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if is_adult { rose } else { theme::ink_3() })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_instance_adult(id_adult.clone(), !is_adult, cx);
                                }))
                                .child("18+"),
                        )
                    })
                    .when(enabled && unhealthy, |row| {
                        row.child(
                            div()
                                .id(SharedString::from(format!("vid-inst-reset-{}", inst.id)))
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
                    .child({
                        let confirming_del =
                            self.modal.confirm_delete_id.as_deref() == Some(inst.id.as_str());
                        div()
                            .id(SharedString::from(format!("vid-inst-del-{}", inst.id)))
                            .h(px(26.))
                            .when(confirming_del, |el| {
                                el.px(px(9.))
                                    .bg(theme::alpha(theme::danger(), 0.18))
                                    .border_1()
                                    .border_color(theme::alpha(theme::danger(), 0.55))
                                    .text_size(px(11.8))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::danger())
                            })
                            .when(!confirming_del, |el| {
                                el.w(px(26.))
                                    .text_size(px(12.5))
                                    .text_color(theme::ink_3())
                                    .hover(|s| {
                                        s.bg(theme::alpha(theme::danger(), 0.14))
                                            .text_color(theme::danger())
                                    })
                            })
                            .rounded(px(7.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .key_context(widgets::CONTROL_CONTEXT)
                            .tab_index(0)
                            .focus_visible(widgets::focus_ring_style)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.modal.confirm_delete_id.as_deref() == Some(id_del.as_str())
                                {
                                    this.delete_instance(id_del.clone(), cx);
                                } else {
                                    this.modal.confirm_delete_id = Some(id_del.clone());
                                    cx.notify();
                                }
                            }))
                            .child(if confirming_del {
                                tr!("确认删除", "確認刪除", "Delete?")
                            } else {
                                "✕"
                            })
                    }),
            )
            .into_any_element()
    }

    /// 独立全屏宽敞的真多行 `Textarea` 批量导入与并发测速预览台。
    fn render_batch_import_section(&self, cx: &Context<Self>) -> AnyElement {
        let supports_adult = self.modal_supports_adult_flag(cx);
        let batch_mark_adult = self.modal.batch_mark_adult;
        let rose: gpui_kit::Hsla = gpui_kit::rgb(0xE87A8D).into();

        let preview_block = self.modal.batch_preview.as_ref().map(|prev| {
            let rows: Vec<AnyElement> = prev
                .items
                .iter()
                .enumerate()
                .map(|(slot_idx, item)| {
                    let is_ok = matches!(item.status, BatchImportItemStatus::Ok { .. });
                    let item_adult = item.is_adult;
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
                                "与已有片源重复，已自动跳过",
                                "與已有片源重複，已自動略過",
                                "Duplicate, skipped"
                            )
                            .to_owned(),
                            theme::ink_3(),
                        ),
                        BatchImportItemStatus::Failed { reason } => (
                            "✕",
                            item.raw_input.clone(),
                            crate::i18n::backend_text(reason),
                            theme::warn(),
                        ),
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
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .when(supports_adult && is_ok, |row| {
                                    row.child(
                                        widgets::mono(div())
                                            .id(SharedString::from(format!(
                                                "vid-batch-item-adult-{slot_idx}"
                                            )))
                                            .h(px(22.))
                                            .px(px(6.5))
                                            .rounded(px(5.))
                                            .border_1()
                                            .border_color(if item_adult {
                                                theme::alpha(rose, 0.52)
                                            } else {
                                                theme::rule()
                                            })
                                            .bg(if item_adult {
                                                theme::alpha(rose, 0.14)
                                            } else {
                                                theme::wash()
                                            })
                                            .hover(|s| {
                                                s.border_color(theme::alpha(rose, 0.48)).text_color(
                                                    if item_adult { rose } else { theme::ink() },
                                                )
                                            })
                                            .flex()
                                            .items_center()
                                            .text_size(px(10.5))
                                            .font_weight(if item_adult {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(if item_adult {
                                                rose
                                            } else {
                                                theme::ink_3()
                                            })
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.toggle_batch_preview_item_adult(slot_idx, cx);
                                            }))
                                            .child("18+"),
                                    )
                                })
                                .child(
                                    div()
                                        .max_w(px(220.))
                                        .truncate()
                                        .text_size(px(11.8))
                                        .text_color(tone)
                                        .child(right_text),
                                ),
                        )
                        .into_any_element()
                })
                .collect();

            div().flex().flex_col().gap(px(6.)).children(rows)
        });

        let ok_count = self.modal.batch_preview.as_ref().map_or(0, |p| p.ok_count);

        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                widgets::mono(div())
                    .w_full()
                    .rounded(px(CONTROL_RADIUS + 2.))
                    .border_1()
                    .border_color(theme::outline())
                    .bg(theme::sunken())
                    .px(px(12.))
                    .py(px(10.))
                    .text_size(px(12.4))
                    .child(
                        Textarea::new(&self.modal.batch_input)
                            .appearance(false)
                            .h(px(184.)),
                    ),
            )
            .when(supports_adult, |col| {
                col.child(
                    div()
                        .id("vid-batch-mark-adult-toggle")
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(CONTROL_RADIUS))
                        .border_1()
                        .border_color(if batch_mark_adult {
                            theme::alpha(rose, 0.45)
                        } else {
                            theme::rule()
                        })
                        .bg(if batch_mark_adult {
                            theme::alpha(rose, 0.08)
                        } else {
                            theme::wash()
                        })
                        .hover(|s| s.border_color(theme::alpha(rose, 0.42)))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_batch_mark_adult(cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    widgets::mono(div())
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .border_1()
                                        .border_color(theme::alpha(rose, 0.4))
                                        .bg(theme::alpha(rose, 0.12))
                                        .text_size(px(10.2))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rose)
                                        .child("18+"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if batch_mark_adult {
                                            theme::ink()
                                        } else {
                                            theme::ink_2()
                                        })
                                        .child(tr!(
                                            "整批标记为成人内容（18+）",
                                            "整批標記為成人內容（18+）",
                                            "Mark entire batch as adult content (18+)"
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .w(px(36.))
                                .h(px(20.))
                                .px(px(2.))
                                .rounded_full()
                                .border_1()
                                .border_color(if batch_mark_adult {
                                    theme::alpha(rose, 0.6)
                                } else {
                                    theme::outline()
                                })
                                .bg(if batch_mark_adult {
                                    theme::alpha(rose, 0.28)
                                } else {
                                    theme::sunken()
                                })
                                .flex()
                                .items_center()
                                .when(batch_mark_adult, |s| s.justify_end())
                                .when(!batch_mark_adult, |s| s.justify_start())
                                .child(div().size(px(14.)).rounded_full().bg(
                                    if batch_mark_adult {
                                        rose
                                    } else {
                                        theme::ink_3()
                                    },
                                )),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::ink_3())
                            .child(tr!(
                                "每行一条「名称 地址」或纯地址，也支持 JSON 清单；自动并发测速去重并跳过失效源",
                                "每行一條「名稱 位址」或純位址，也支援 JSON 清單；自動並行測速去重並略過失效源",
                                "One \"Name URL\" or URL per line, or a JSON array. Auto-tests, deduplicates, and skips unreachable URLs."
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
                                    if ok_count > 0 {
                                        Kind::Secondary
                                    } else {
                                        Kind::Primary
                                    },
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

    /// 独立全宽的单条手动添加表单（100% 按连接器 `instances.fields` 动态渲染）。
    fn render_single_add_section(&self, cx: &Context<Self>) -> AnyElement {
        let fields = self
            .selected_modal_spec(cx)
            .map(|s| s.fields)
            .unwrap_or_default();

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
                                .py(px(6.))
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
                                        .text_size(px(12.8))
                                        .text_color(theme::ink_2())
                                        .child(text_label),
                                )
                                .child(
                                    div()
                                        .w(px(36.))
                                        .h(px(20.))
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
                                        .child(div().size(px(14.)).rounded_full().bg(if val {
                                            theme::accent()
                                        } else {
                                            theme::ink_3()
                                        })),
                                )
                                .into_any_element(),
                        );
                    }
                    UiField::Enum {
                        key,
                        label,
                        label_i18n,
                        options,
                        value,
                        ..
                    } => {
                        let current_val = self
                            .modal
                            .single_enum_values
                            .get(key)
                            .map(String::as_str)
                            .unwrap_or(value.as_str());
                        let text_label = i18n::plugin(label, label_i18n).to_owned();
                        let submitting = self.modal.single_submitting;
                        let pills: Vec<AnyElement> = options
                            .iter()
                            .enumerate()
                            .map(|(idx, opt)| {
                                let selected = current_val == opt.value;
                                let opt_label =
                                    i18n::plugin(&opt.label, &opt.label_i18n).to_owned();
                                let key_click = key.clone();
                                let val_click = opt.value.clone();
                                let key_kbd = key.clone();
                                let val_kbd = opt.value.clone();
                                div()
                                    .id(SharedString::from(format!("vid-single-enum-{key}-{idx}")))
                                    .h(px(28.))
                                    .px(px(10.))
                                    .rounded(px(7.))
                                    .border_1()
                                    .border_color(if selected {
                                        theme::alpha(theme::accent(), 0.55)
                                    } else {
                                        theme::outline()
                                    })
                                    .bg(if selected {
                                        theme::alpha(theme::accent(), 0.16)
                                    } else {
                                        theme::sunken()
                                    })
                                    .when(!submitting, |el| {
                                        el.hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                            .cursor_pointer()
                                    })
                                    .flex()
                                    .items_center()
                                    .text_size(px(12.))
                                    .font_weight(if selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if selected {
                                        theme::accent()
                                    } else {
                                        theme::ink_2()
                                    })
                                    .key_context(widgets::CONTROL_CONTEXT)
                                    .tab_index(0)
                                    .focus_visible(widgets::focus_ring_style)
                                    .on_key_down(cx.listener(move |this, event, _, cx| {
                                        if !this.modal.single_submitting
                                            && widgets::is_keyboard_activate(event)
                                        {
                                            cx.stop_propagation();
                                            this.modal
                                                .single_enum_values
                                                .insert(key_kbd.clone(), val_kbd.clone());
                                            this.modal.single_error = None;
                                            cx.notify();
                                        }
                                    }))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !this.modal.single_submitting {
                                            this.modal
                                                .single_enum_values
                                                .insert(key_click.clone(), val_click.clone());
                                            this.modal.single_error = None;
                                            cx.notify();
                                        }
                                    }))
                                    .child(opt_label)
                                    .into_any_element()
                            })
                            .collect();
                        field_rows.push(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .text_size(px(12.2))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::ink_2())
                                        .child(text_label),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.))
                                        .children(pills),
                                )
                                .into_any_element(),
                        );
                    }
                    UiField::Otp { .. } => {}
                }
            }
        }

        let has_declared_name_field = fields.iter().any(|f| f.key() == "name");
        if !fields.is_empty() && !has_declared_name_field {
            field_rows.push(render_dynamic_text_field(
                tr!(
                    "自定义名称（可选，留空自动采用探活站点名）",
                    "自訂名稱（可選，留空自動採用探活站點名）",
                    "Custom name (optional, leave blank to use verified site name)"
                )
                .to_owned(),
                &self.modal.single_custom_name_input,
            ));
        }

        div()
            .p(px(16.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(12.))
            .children(field_rows)
            .when_some(self.modal.single_error.clone(), |col, err| {
                col.child(widgets::error_text(err).text_size(px(12.)))
            })
            .child(
                div().pt(px(4.)).flex().justify_end().child(
                    Button::new(
                        "vid-single-save-btn",
                        if self.modal.single_submitting {
                            tr!("校验中…", "校驗中…", "Verifying…")
                        } else {
                            tr!("校验并保存片源", "校驗並儲存片源", "Verify & save")
                        },
                        Kind::Primary,
                    )
                    .size(Size::Small)
                    .disabled(self.modal.single_submitting)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.submit_single_instance(window, cx);
                    })),
                ),
            )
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
        .gap(px(5.))
        .child(
            div()
                .text_size(px(12.2))
                .font_weight(FontWeight::MEDIUM)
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
