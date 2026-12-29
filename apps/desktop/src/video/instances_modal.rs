//! 同构多源实例管理与批量导入测速模态窗：
//! 同一窗口页签切换 `影视实例源 (provides.video)` 与 `磁力索引源 (provides.torrent)`，
//! 支持单条添加、多行/JSON 批量粘贴并发 `validate_instance` 探活测速与去重预览、启停开关与熔断冷却重置。

use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use solen_app::{BatchImportItemStatus, InstanceContractKind};

use super::{VideoEvent, VideoState, unix_now_ms};
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Size};
use crate::{i18n, theme};

impl VideoState {
    /// 渲染同构多源实例管理模态窗（未打开时返回 `None`）。
    pub fn render_instances_modal(
        &self,
        width: f32,
        height: f32,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if !self.modal.open {
            return None;
        }
        let sheet_w = 860_f32.min((width - 32.).max(340.));
        let max_sheet_h = (height - 84.).max(320.);
        let tab = self.modal.tab;
        let is_vod = tab == InstanceContractKind::Video;
        let list = if is_vod {
            &self.video_instances
        } else {
            &self.torrent_instances
        };
        let plugins = self.contract_plugins(tab, cx);
        let now_ms = unix_now_ms();

        let plugin_selector: AnyElement = if plugins.is_empty() {
            div()
                .px(px(12.))
                .py(px(9.))
                .rounded(px(CONTROL_RADIUS))
                .border_1()
                .border_color(theme::alpha(theme::warn(), 0.36))
                .bg(theme::alpha(theme::warn(), 0.08))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::ink_2())
                        .child(if is_vod {
                            tr!(
                                "当前尚未安装实现 provides.video 的协议第 3 版影视适配器插件。",
                                "目前尚未安裝實作 provides.video 的協議第 3 版影視適配器外掛。",
                                "No protocol v3 video adapter plugin installed yet."
                            )
                        } else {
                            tr!(
                                "当前尚未安装实现 provides.torrent 的协议第 3 版磁力索引插件。",
                                "目前尚未安裝實作 provides.torrent 的協議第 3 版磁力索引外掛。",
                                "No protocol v3 torrent indexer plugin installed yet."
                            )
                        }),
                )
                .child(
                    Button::new(
                        "inst-modal-open-plugins",
                        tr!("前往插件管理 →", "前往外掛管理 →", "Open Plugins →"),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_instances_modal(cx);
                        cx.emit(VideoEvent::OpenPlugins);
                    })),
                )
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::ink_3())
                        .child(tr!("适配器插件：", "適配器外掛：", "Adapter:")),
                )
                .children(plugins.iter().map(|p| {
                    let pid = p.id.clone();
                    let active = self.modal.selected_plugin_id.as_deref() == Some(pid.as_str());
                    let label = i18n::plugin(&p.name, &p.name_i18n).to_owned();
                    div()
                        .id(SharedString::from(format!("inst-plug-{pid}")))
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(px(7.))
                        .border_1()
                        .border_color(if active {
                            theme::alpha(theme::accent(), 0.50)
                        } else {
                            theme::rule()
                        })
                        .bg(if active {
                            theme::alpha(theme::accent(), 0.14)
                        } else {
                            theme::wash()
                        })
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .text_color(if active { theme::ink() } else { theme::ink_2() })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_modal_plugin(pid.clone(), cx);
                        }))
                        .child(label)
                }))
                .into_any_element()
        };

        // 实例列表行
        let inst_rows: Vec<AnyElement> = list
            .iter()
            .enumerate()
            .map(|(idx, inst)| {
                let circuit = inst.is_circuit_open(now_ms);
                let dot_color = if !inst.enabled {
                    theme::alpha(theme::ink(), 0.25)
                } else if circuit {
                    theme::warn()
                } else {
                    theme::accent()
                };
                let badge_text = if !inst.enabled {
                    tr!("已停用", "已停用", "Disabled").to_owned()
                } else if circuit {
                    tr!("超时 >3.5s · 已熔断", "逾時 >3.5s · 已熔斷", "Circuit open").to_owned()
                } else if let Some(ms) = inst.last_latency_ms {
                    format!("{ms} ms")
                } else {
                    tr!("未探测", "未探測", "Unprobed").to_owned()
                };
                let display_url = inst.display_url().unwrap_or_default();
                let id_toggle = inst.id.clone();
                let next_enabled = !inst.enabled;
                let id_reset = inst.id.clone();
                let id_del = inst.id.clone();

                div()
                    .p(px(10.))
                    .rounded(px(CONTROL_RADIUS))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(if inst.enabled {
                        theme::wash()
                    } else {
                        theme::sunken()
                    })
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        widgets::mono(div())
                            .w(px(22.))
                            .text_size(px(11.5))
                            .text_color(theme::ink_3())
                            .child(format!("#{}", idx + 1)),
                    )
                    .child(widgets::dot(dot_color, 7.))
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
                                            .truncate()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme::ink())
                                            .child(inst.name.clone()),
                                    )
                                    .child(
                                        widgets::mono(div())
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded(px(5.))
                                            .border_1()
                                            .border_color(theme::rule())
                                            .text_size(px(10.5))
                                            .text_color(theme::ink_3())
                                            .child(inst.plugin_id.clone()),
                                    )
                                    .when(inst.is_adult, |row| {
                                        row.child(
                                            div()
                                                .px(px(5.))
                                                .py(px(1.))
                                                .rounded(px(5.))
                                                .bg(theme::alpha(theme::warn(), 0.14))
                                                .text_size(px(10.5))
                                                .text_color(theme::warn())
                                                .child("18+"),
                                        )
                                    }),
                            )
                            .when(!display_url.is_empty(), |col| {
                                col.child(
                                    widgets::mono(div())
                                        .truncate()
                                        .text_size(px(11.3))
                                        .text_color(theme::ink_3())
                                        .child(display_url),
                                )
                            }),
                    )
                    .child(
                        widgets::mono(div())
                            .px(px(8.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .bg(if circuit {
                                theme::alpha(theme::warn(), 0.14)
                            } else if inst.enabled {
                                theme::alpha(theme::accent(), 0.12)
                            } else {
                                theme::wash()
                            })
                            .text_size(px(11.))
                            .text_color(if circuit {
                                theme::warn()
                            } else if inst.enabled {
                                theme::accent()
                            } else {
                                theme::ink_3()
                            })
                            .child(badge_text),
                    )
                    .when(circuit, |row| {
                        row.child(
                            Button::new(
                                SharedString::from(format!("inst-reset-{idx}")),
                                tr!("恢复", "恢復", "Reset"),
                                Kind::Text,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.reset_instance_circuit(id_reset.clone(), cx);
                                },
                            )),
                        )
                    })
                    .child(
                        Button::new(
                            SharedString::from(format!("inst-toggle-{idx}")),
                            if inst.enabled {
                                tr!("停用", "停用", "Disable")
                            } else {
                                tr!("启用", "啟用", "Enable")
                            },
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_instance_enabled(id_toggle.clone(), next_enabled, cx);
                        })),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!("inst-del-{idx}")),
                            tr!("删除", "刪除", "Remove"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.delete_instance(id_del.clone(), cx);
                        })),
                    )
                    .into_any_element()
            })
            .collect();

        // 单条添加表单
        let single_box = self.modal.single_open.then(|| {
            let adult_on = self.modal.single_is_adult;
            div()
                .p(px(12.))
                .rounded(px(CONTROL_RADIUS + 2.))
                .border_1()
                .border_color(theme::outline())
                .bg(theme::sunken())
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::ink())
                        .child(tr!(
                            "添加单个实例源",
                            "新增單個實例源",
                            "Add single instance"
                        )),
                )
                .child(
                    div()
                        .grid()
                        .grid_cols(2)
                        .gap(px(8.))
                        .child(
                            div()
                                .h(px(34.))
                                .px(px(10.))
                                .rounded(px(8.))
                                .border_1()
                                .border_color(theme::rule())
                                .bg(theme::bg())
                                .flex()
                                .items_center()
                                .text_size(px(12.5))
                                .child(Input::new(&self.modal.single_name_input).appearance(false)),
                        )
                        .child(
                            div()
                                .h(px(34.))
                                .px(px(10.))
                                .rounded(px(8.))
                                .border_1()
                                .border_color(theme::rule())
                                .bg(theme::bg())
                                .flex()
                                .items_center()
                                .text_size(px(12.5))
                                .child(Input::new(&self.modal.single_url_input).appearance(false)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .h(px(34.))
                                .px(px(10.))
                                .rounded(px(8.))
                                .border_1()
                                .border_color(theme::rule())
                                .bg(theme::bg())
                                .flex()
                                .items_center()
                                .text_size(px(12.5))
                                .child(Input::new(&self.modal.single_key_input).appearance(false)),
                        )
                        .child(
                            div()
                                .id("inst-single-adult-toggle")
                                .h(px(34.))
                                .px(px(10.))
                                .rounded(px(8.))
                                .border_1()
                                .border_color(if adult_on {
                                    theme::alpha(theme::warn(), 0.52)
                                } else {
                                    theme::rule()
                                })
                                .bg(if adult_on {
                                    theme::alpha(theme::warn(), 0.14)
                                } else {
                                    theme::wash()
                                })
                                .flex()
                                .items_center()
                                .text_size(px(12.))
                                .text_color(if adult_on {
                                    theme::warn()
                                } else {
                                    theme::ink_2()
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.modal.single_is_adult = !this.modal.single_is_adult;
                                    cx.notify();
                                }))
                                .child(tr!(
                                    "成人内容（默认隐藏）",
                                    "成人內容（預設隱藏）",
                                    "Adult (hidden)"
                                )),
                        )
                        .child(
                            Button::new(
                                "inst-single-submit",
                                tr!("保存实例", "儲存實例", "Save"),
                                Kind::Primary,
                            )
                            .size(Size::Small)
                            .disabled(plugins.is_empty())
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.submit_single_instance(window, cx);
                                },
                            )),
                        ),
                )
                .when_some(self.modal.single_error.clone(), |col, err| {
                    col.child(widgets::error_text(err))
                })
        });

        // 批量导入与并发探活测速预览面板
        let batch_box = self.modal.batch_open.then(|| {
            let preview_el = self.modal.batch_preview.as_ref().map(|preview| {
                let ok_n = preview.ok_count;
                let dup_n = preview.duplicate_count;
                let fail_n = preview.failed_count;
                let rows: Vec<AnyElement> = preview
                    .items
                    .iter()
                    .map(|item| {
                        let safe_display = if item.raw_input.trim_start().starts_with("http://")
                            || item.raw_input.trim_start().starts_with("https://")
                        {
                            solen_app::sanitize_url_for_display(&item.raw_input)
                        } else {
                            item.raw_input.clone()
                        };
                        let (title, msg, badge_text, badge_color) = match &item.status {
                            BatchImportItemStatus::Ok { name, latency_ms } => (
                                name.clone(),
                                safe_display,
                                tr_format!("可用 · {latency_ms} ms", "可用 · {latency_ms} ms", "OK · {latency_ms} ms"),
                                theme::accent(),
                            ),
                            BatchImportItemStatus::Duplicate { existing_name } => (
                                safe_display,
                                tr_format!("与已有实例「{existing_name}」地址重复", "與已有實例「{existing_name}」位址重複", "Duplicate of {existing_name}"),
                                tr!("重复跳过", "重複略過", "Duplicate").to_owned(),
                                theme::ink_3(),
                            ),
                            BatchImportItemStatus::Failed { reason } => (
                                safe_display,
                                reason.clone(),
                                tr!("失败剔除", "失敗剔除", "Failed").to_owned(),
                                theme::warn(),
                            ),
                        };
                        div()
                            .px(px(10.))
                            .py(px(7.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(theme::rule())
                            .bg(theme::bg())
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
                                            .truncate()
                                            .text_size(px(12.3))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme::ink())
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(11.2))
                                            .text_color(theme::ink_3())
                                            .child(msg),
                                    ),
                            )
                            .child(
                                widgets::mono(div())
                                    .flex_none()
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(px(5.))
                                    .bg(theme::wash())
                                    .text_size(px(11.))
                                    .text_color(badge_color)
                                    .child(badge_text),
                            )
                            .into_any_element()
                    })
                    .collect();

                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(div().flex().flex_col().gap(px(5.)).children(rows))
                    .child(
                        div()
                            .pt(px(4.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div().text_size(px(11.8)).text_color(theme::ink_3()).child(
                                    tr_format!(
                                        "预览结果：{ok_n} 条通过可写入 · {dup_n} 条重复跳过 · {fail_n} 条失败自动剔除",
                                        "預覽結果：{ok_n} 條通過可寫入 · {dup_n} 條重複略過 · {fail_n} 條失敗自動剔除",
                                        "Preview: {ok_n} ready · {dup_n} duplicate · {fail_n} failed"
                                    ),
                                ),
                            )
                            .child(
                                Button::new(
                                    "inst-batch-confirm",
                                    tr_format!(
                                        "确认写入 {ok_n} 个可用实例",
                                        "確認寫入 {ok_n} 個可用實例",
                                        "Import {ok_n} valid instances"
                                    ),
                                    Kind::Primary,
                                )
                                .size(Size::Small)
                                .disabled(ok_n == 0)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_batch_import(window, cx);
                                })),
                            ),
                    )
            });

            div()
                .p(px(12.))
                .rounded(px(CONTROL_RADIUS + 2.))
                .border_1()
                .border_color(theme::outline())
                .bg(theme::sunken())
                .flex()
                .flex_col()
                .gap(px(9.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::ink())
                                .child(tr!(
                                    "批量导入（多行地址或 JSON 清单，自动并发探活测速与 URL 去重）",
                                    "批次匯入（多行位址或 JSON 清單，自動並行探活測速與 URL 去重）",
                                    "Batch import (lines or JSON array, concurrent probe & dedupe)"
                                )),
                        )
                        .child(
                            widgets::mono(div())
                                .text_size(px(11.))
                                .text_color(theme::ink_3())
                                .child("lines / json"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .h(px(36.))
                                .px(px(10.))
                                .rounded(px(8.))
                                .border_1()
                                .border_color(theme::rule())
                                .bg(theme::bg())
                                .flex()
                                .items_center()
                                .text_size(px(12.5))
                                .child(Input::new(&self.modal.batch_input).appearance(false)),
                        )
                        .child(
                            Button::new(
                                "inst-batch-probe",
                                if self.modal.batch_probing {
                                    tr!("并发探活中…", "並行探活中…", "Probing…")
                                } else {
                                    tr!("并发探活预览", "並行探活預覽", "Probe & preview")
                                },
                                Kind::Primary,
                            )
                            .size(Size::Small)
                            .disabled(self.modal.batch_probing || plugins.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.run_batch_import_preview(cx);
                            })),
                        ),
                )
                .when_some(self.modal.batch_error.clone(), |col, err| {
                    col.child(widgets::error_text(err))
                })
                .children(preview_el)
        });

        let sheet = div()
            .id("instances-modal-sheet")
            .occlude()
            .w(px(sheet_w))
            .max_h(px(max_sheet_h))
            .rounded(px(CONTAINER_RADIUS + 2.))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::bg())
            .overflow_hidden()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            // Header
            .child(
                div()
                    .px(px(18.))
                    .py(px(13.))
                    .border_b_1()
                    .border_color(theme::rule())
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink())
                                    .child(tr!(
                                        "多源实例管理与批量导入",
                                        "多源實例管理與批次匯入",
                                        "Multi-source instances & batch import"
                                    )),
                            )
                            .child(
                                div()
                                    .px(px(8.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(theme::rule())
                                    .bg(theme::wash())
                                    .text_size(px(11.))
                                    .text_color(theme::ink_3())
                                    .child(tr!("零内置预设站点", "零內建預設站點", "Zero built-in sites")),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                Button::new(
                                    "inst-probe-all",
                                    if self.modal.probing_all {
                                        tr!("探活中…", "探活中…", "Probing…")
                                    } else {
                                        tr!("全部重新探活", "全部重新探活", "Probe all")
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
                                Button::new(
                                    "inst-modal-close",
                                    tr!("关闭", "關閉", "Close"),
                                    Kind::Text,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.close_instances_modal(cx);
                                })),
                            ),
                    ),
            )
            // Subbar: Video vs Torrent tab + actions
            .child(
                div()
                    .px(px(18.))
                    .py(px(10.))
                    .border_b_1()
                    .border_color(theme::rule())
                    .flex_none()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .id("inst-tab-video")
                                    .h(px(30.))
                                    .px(px(11.))
                                    .rounded(px(8.))
                                    .border_1()
                                    .border_color(if is_vod {
                                        theme::alpha(theme::accent(), 0.48)
                                    } else {
                                        theme::rule()
                                    })
                                    .bg(if is_vod {
                                        theme::alpha(theme::accent(), 0.14)
                                    } else {
                                        theme::wash()
                                    })
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .text_size(px(12.5))
                                    .text_color(if is_vod { theme::ink() } else { theme::ink_2() })
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_instances_modal(
                                            InstanceContractKind::Video,
                                            this.modal.batch_open,
                                            cx,
                                        );
                                    }))
                                    .child(tr!("影视实例源", "影視實例源", "Video instances"))
                                    .child(
                                        widgets::mono(div())
                                            .text_size(px(11.))
                                            .text_color(theme::ink_3())
                                            .child(format!("({})", self.video_instances.len())),
                                    ),
                            )
                            .child(
                                div()
                                    .id("inst-tab-torrent")
                                    .h(px(30.))
                                    .px(px(11.))
                                    .rounded(px(8.))
                                    .border_1()
                                    .border_color(if !is_vod {
                                        theme::alpha(theme::accent(), 0.48)
                                    } else {
                                        theme::rule()
                                    })
                                    .bg(if !is_vod {
                                        theme::alpha(theme::accent(), 0.14)
                                    } else {
                                        theme::wash()
                                    })
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .text_size(px(12.5))
                                    .text_color(if !is_vod { theme::ink() } else { theme::ink_2() })
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_instances_modal(
                                            InstanceContractKind::Torrent,
                                            this.modal.batch_open,
                                            cx,
                                        );
                                    }))
                                    .child(tr!("磁力索引源", "磁力索引源", "Torrent indexers"))
                                    .child(
                                        widgets::mono(div())
                                            .text_size(px(11.))
                                            .text_color(theme::ink_3())
                                            .child(format!("({})", self.torrent_instances.len())),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Button::new(
                                    "inst-toggle-single",
                                    tr!("+ 添加单条", "+ 新增單條", "+ Add one"),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.modal.single_open = !this.modal.single_open;
                                    cx.notify();
                                })),
                            )
                            .child(
                                Button::new(
                                    "inst-toggle-batch",
                                    tr!("+ 批量导入", "+ 批次匯入", "+ Batch import"),
                                    if self.modal.batch_open {
                                        Kind::Primary
                                    } else {
                                        Kind::Secondary
                                    },
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.modal.batch_open = !this.modal.batch_open;
                                    cx.notify();
                                })),
                            ),
                    ),
            )
            // Body
            .child(
                div()
                    .id("inst-modal-body-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p(px(16.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .when_some(self.modal.probe_feedback.clone(), |col, msg| {
                        col.child(
                            div()
                                .px(px(10.))
                                .py(px(7.))
                                .rounded(px(8.))
                                .bg(theme::alpha(theme::accent(), 0.10))
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .child(msg),
                        )
                    })
                    .child(plugin_selector)
                    .children(single_box)
                    .children(batch_box)
                    .when(inst_rows.is_empty(), |col| {
                        col.child(
                            div()
                                .py(px(22.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(12.5))
                                .text_color(theme::ink_3())
                                .child(tr!(
                                    "当前页签尚无已保存实例，可通过上方「+ 添加单条」或「+ 批量导入」配置。",
                                    "目前頁籤尚無已儲存實例，可透過上方「+ 新增單條」或「+ 批次匯入」配置。",
                                    "No saved instances in this tab yet. Add one or batch import above."
                                )),
                        )
                    })
                    .when(!inst_rows.is_empty(), |col| {
                        col.child(div().flex().flex_col().gap(px(7.)).children(inst_rows))
                    }),
            );

        Some(
            div()
                .id("instances-modal-scrim")
                .occlude()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .px(px(16.))
                .py(px(40.))
                .bg(theme::alpha(gpui_kit::black(), 0.56))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.close_instances_modal(cx);
                    }),
                )
                .child(sheet)
                .into_any_element(),
        )
    }
}
