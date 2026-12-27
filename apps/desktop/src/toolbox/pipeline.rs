//! 媒体处理工作台主渲染、顶栏、横向模块化组装流水线、单层参数检查器与真实浮动下拉菜单覆盖层。
//!
//! 所有内置步骤与协议第 3 版插件步骤均通过 `PipelineStepCatalogItem` 与 `PostprocessParamSpec`
//! 声明式动态渲染；界面文案直白清晰、零裸 JSON、零特定插件名硬编码。

use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, Hsla, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
    div, px,
};
use solen_app::plugin::PostprocessParamSpec;
use solen_app::{
    AutoTriggerRule, PROCESSOR_LOSSLESS, PROCESSOR_TRANSCODE, PipelineStep,
    PipelineStepCatalogItem, PipelineStepGroup,
};

use super::{OpenMenu, ToolboxEvent, ToolboxView, auto_trigger_label};
use crate::shell::single_column;
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Size, Toward};
use crate::{format, theme};

const SIDE_PAD: f32 = 18.;

impl Render for ToolboxView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let single = single_column(window);
        let sidebar = self.render_sidebar(single, cx);
        let main_area = self.render_main_canvas(cx);
        let floating_menu =
            (self.open_menu != OpenMenu::None).then(|| self.render_floating_overlay(cx));

        div()
            .relative()
            .flex_1()
            .min_h_0()
            .bg(theme::alpha(theme::bg(), 0.88))
            .flex()
            .flex_col()
            .px(px(SIDE_PAD))
            .pt(px(10.))
            .pb(px(14.))
            .child(widgets::anchor_probe(&self.anchors, "toolbox-root"))
            .child(if single {
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(sidebar)
                    .child(main_area)
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .gap(px(16.))
                    .child(sidebar)
                    .child(main_area)
                    .into_any_element()
            })
            .children(floating_menu)
    }
}

impl ToolboxView {
    fn render_main_canvas(&self, cx: &Context<Self>) -> Div {
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(self.render_workspace_topbar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .id("pp-canvas-scroll")
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(12.))
                            .pb(px(6.))
                            .child(self.render_timeline_section(cx))
                            .child(self.render_pipeline_strip(cx))
                            .child(self.render_step_inspector(cx))
                            .when_some(self.feedback.as_ref(), |col, (msg, is_err)| {
                                let color = if *is_err {
                                    theme::danger()
                                } else {
                                    theme::accent()
                                };
                                col.child(
                                    div()
                                        .px(px(12.))
                                        .py(px(8.))
                                        .rounded(px(CONTROL_RADIUS))
                                        .border_1()
                                        .border_color(theme::alpha(color, 0.45))
                                        .bg(theme::alpha(color, 0.09))
                                        .text_size(px(12.))
                                        .text_color(color)
                                        .child(msg.clone()),
                                )
                            }),
                    ),
            )
            .child(self.render_bottom_bar(cx))
    }

    /// 右侧工作台顶栏（`50px`）：预设名称输入、`已修改` 标记、`新下载自动应用 ▾`、`保存预设` 与关闭按钮。
    fn render_workspace_topbar(&self, cx: &Context<Self>) -> Div {
        let trigger_text = auto_trigger_label(&self.auto_trigger);
        let auto_on = self.auto_trigger.is_auto();
        let menu_open = self.open_menu == OpenMenu::AutoTrigger;

        div()
            .h(px(48.))
            .flex_none()
            .pb(px(8.))
            .border_b_1()
            .border_color(theme::rule())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .w(px(260.))
                            .max_w_full()
                            .h(px(32.))
                            .px(px(10.))
                            .rounded(px(CONTROL_RADIUS))
                            .border_1()
                            .border_color(theme::outline())
                            .bg(theme::sunken())
                            .flex()
                            .items_center()
                            .child(Input::new(&self.preset_name_input).appearance(false)),
                    )
                    .when(self.dirty || self.active_preset_id.is_none(), |row| {
                        row.child(
                            div()
                                .flex_none()
                                .px(px(7.))
                                .py(px(2.))
                                .rounded(px(6.))
                                .bg(theme::alpha(theme::warn(), 0.14))
                                .text_size(px(11.))
                                .text_color(theme::warn())
                                .child(tr!("未保存", "未儲存", "Unsaved")),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("pp-auto-trigger-btn")
                            .relative()
                            .h(px(30.))
                            .px(px(10.))
                            .rounded(px(CONTROL_RADIUS))
                            .border_1()
                            .border_color(if menu_open || auto_on {
                                theme::alpha(theme::accent(), 0.52)
                            } else {
                                theme::outline()
                            })
                            .bg(if auto_on {
                                theme::alpha(theme::accent(), 0.12)
                            } else {
                                theme::wash()
                            })
                            .hover(|s| s.bg(theme::hover()))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(12.))
                            .text_color(if auto_on {
                                theme::ink()
                            } else {
                                theme::ink_2()
                            })
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_menu = if this.open_menu == OpenMenu::AutoTrigger {
                                    OpenMenu::None
                                } else {
                                    OpenMenu::AutoTrigger
                                };
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::ink_3())
                                    .child(tr!(
                                        "新下载自动应用：",
                                        "新下載自動套用：",
                                        "Auto on new:"
                                    )),
                            )
                            .child(div().font_weight(FontWeight::MEDIUM).child(trigger_text))
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(theme::ink_3())
                                    .child(if menu_open { "▴" } else { "▾" }),
                            )
                            .child(widgets::anchor_probe(&self.anchors, "pp-auto-trigger-btn")),
                    )
                    .child(
                        Button::new(
                            "pp-save-preset",
                            tr!("保存预设", "儲存預設", "Save preset"),
                            if self.dirty || self.active_preset_id.is_none() {
                                Kind::Secondary
                            } else {
                                Kind::Text
                            },
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.save_current_preset(false, window, cx);
                        })),
                    )
                    .child(
                        div()
                            .id("pp-close-workbench")
                            .h(px(30.))
                            .px(px(10.))
                            .rounded(px(CONTROL_RADIUS))
                            .border_1()
                            .border_color(theme::rule())
                            .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(12.))
                            .text_color(theme::ink_2())
                            .cursor_pointer()
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ToolboxEvent::Dismissed)))
                            .child(tr!("关闭", "關閉", "Close"))
                            .child(widgets::kbd("Esc")),
                    ),
            )
    }

    /// 横向模块化组装流水线：`输入源 → [01] → [02] → [+ 添加步骤 ▾] → 输出成品`
    fn render_pipeline_strip(&self, cx: &Context<Self>) -> Div {
        let all_lossless = self.is_all_lossless();
        let enabled_count = self.steps.iter().filter(|s| s.enabled).count();
        let hw_summary = self.transcode_env.as_ref().and_then(|env| {
            let has_transcode = self
                .steps
                .iter()
                .any(|s| s.enabled && s.processor == PROCESSOR_TRANSCODE);
            if !has_transcode {
                return None;
            }
            let Some(ffmpeg) = env.active_ffmpeg.as_ref() else {
                return Some(
                    tr!(
                        "缺少 FFmpeg 编码器",
                        "缺少 FFmpeg 編碼器",
                        "FFmpeg unavailable"
                    )
                    .to_owned(),
                );
            };
            ffmpeg
                .preferred_h264
                .as_ref()
                .or(ffmpeg.preferred_hevc.as_ref())
                .map(|enc| format!("{} · {}", enc.accel.label(), enc.name))
        });

        let source_label = self
            .source_path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                tr!("任意匹配下载", "任意符合下載", "Any matching download").to_owned()
            });

        let output_preview = self
            .source_path
            .as_ref()
            .and_then(|src| {
                self.tasks
                    .read(cx)
                    .service()
                    .postprocess_preview_output_path(src, &self.steps, self.output_dir.as_deref())
            })
            .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_owned))
            .unwrap_or_else(|| self.fallback_output_hint());

        let mut nodes: Vec<AnyElement> = Vec::new();
        // 输入源节点
        nodes.push(
            div()
                .w(px(142.))
                .flex_none()
                .p(px(10.))
                .rounded(px(CONTROL_RADIUS))
                .border_1()
                .border_color(theme::rule())
                .bg(theme::moon())
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::ink_3())
                        .child(tr!("输入源", "輸入源", "Input")),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::ink())
                        .child(source_label),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme::ink_3())
                        .child(tr!("只读保护", "唯讀保護", "Read-only")),
                )
                .into_any_element(),
        );

        for (idx, step) in self.steps.iter().enumerate() {
            nodes.push(render_pipe_arrow());
            nodes.push(self.render_step_card(idx, step, cx));
        }

        // [+ 添加步骤 ▾] 卡片
        nodes.push(render_pipe_arrow());
        let add_open = self.open_menu == OpenMenu::AddStep;
        nodes.push(
            div()
                .id("pp-add-step-trigger")
                .relative()
                .w(px(126.))
                .flex_none()
                .min_h(px(74.))
                .p(px(10.))
                .rounded(px(CONTROL_RADIUS))
                .border_1()
                .border_color(if add_open {
                    theme::accent()
                } else {
                    theme::outline()
                })
                .bg(if add_open {
                    theme::alpha(theme::accent(), 0.12)
                } else {
                    theme::wash()
                })
                .hover(|s| {
                    s.bg(theme::hover())
                        .border_color(theme::alpha(theme::accent(), 0.55))
                })
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(4.))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_menu = if this.open_menu == OpenMenu::AddStep {
                        OpenMenu::None
                    } else {
                        OpenMenu::AddStep
                    };
                    cx.notify();
                }))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::ink())
                        .child(tr!("+ 添加步骤 ▾", "+ 新增步驟 ▾", "+ Add step ▾")),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme::ink_3())
                        .child(tr!("内置与插件", "內建與外掛", "Built-in & plugins")),
                )
                .child(widgets::anchor_probe(&self.anchors, "pp-add-step-trigger"))
                .into_any_element(),
        );

        // 输出成品节点
        nodes.push(render_pipe_arrow());
        nodes.push(
            div()
                .w(px(164.))
                .flex_none()
                .p(px(10.))
                .rounded(px(CONTROL_RADIUS))
                .border_1()
                .border_color(if all_lossless {
                    theme::alpha(theme::accent(), 0.45)
                } else {
                    theme::rule()
                })
                .bg(if all_lossless {
                    theme::alpha(theme::accent(), 0.08)
                } else {
                    theme::moon()
                })
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if all_lossless {
                                    theme::accent()
                                } else {
                                    theme::ink_3()
                                })
                                .child(tr!("输出成品", "輸出成品", "Output")),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(if all_lossless {
                                    theme::accent()
                                } else {
                                    theme::ink_2()
                                })
                                .child(if all_lossless {
                                    tr!("零重编码", "零重編碼", "Lossless").to_owned()
                                } else {
                                    tr_format!(
                                        "{enabled_count} 步",
                                        "{enabled_count} 步",
                                        "{enabled_count} steps"
                                    )
                                }),
                        ),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::ink())
                        .child(output_preview),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme::ink_3())
                        .child(tr!(
                            "重名自动编号",
                            "重名自動編號",
                            "Auto-number on conflict"
                        )),
                )
                .into_any_element(),
        );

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
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink())
                                    .child(tr!("处理流水线", "處理流水線", "Processing Pipeline")),
                            )
                            .child(
                                div()
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .bg(if all_lossless {
                                        theme::alpha(theme::accent(), 0.14)
                                    } else {
                                        theme::alpha(theme::proc(), 0.14)
                                    })
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if all_lossless {
                                        theme::accent()
                                    } else {
                                        theme::proc()
                                    })
                                    .child(if all_lossless {
                                        tr!("全程零重编码", "全程零重編碼", "100% Lossless")
                                            .to_owned()
                                    } else {
                                        tr_format!(
                                            "{enabled_count} 步串联",
                                            "{enabled_count} 步串聯",
                                            "{enabled_count}-step chain"
                                        )
                                    }),
                            )
                            .when_some(hw_summary, |row, hw| {
                                row.child(
                                    div()
                                        .px(px(7.))
                                        .py(px(2.))
                                        .rounded(px(6.))
                                        .bg(theme::alpha(theme::warn(), 0.12))
                                        .text_size(px(11.))
                                        .text_color(theme::warn())
                                        .child(hw),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::ink_3())
                            .child(tr!(
                                "点击任意步骤在下方调整参数",
                                "點擊任意步驟在下方調整參數",
                                "Click any step to edit parameters below"
                            )),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .overflow_x_scrollbar()
                    .id("pp-steps-strip-scroll")
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .pb(px(4.))
                            .children(nodes),
                    ),
            )
    }

    fn render_step_card(&self, idx: usize, step: &PipelineStep, cx: &Context<Self>) -> AnyElement {
        let selected = self.selected_step == Some(idx);
        let item = self.catalog_item(&step.processor, &step.action);
        let title = item
            .map(|c| crate::i18n::plugin(&c.title, &c.title_i18n).to_owned())
            .unwrap_or_else(|| step.action.clone());
        let badge = item
            .map(|c| crate::i18n::plugin(&c.badge, &c.badge_i18n).to_owned())
            .unwrap_or_else(|| {
                if step.plugin_id().is_some() {
                    tr!("插件", "外掛", "Plugin").to_owned()
                } else {
                    tr!("步骤", "步驟", "Step").to_owned()
                }
            });
        let color = step_accent_color(step, item);
        let param_brief = summarize_step_params(step, item);

        div()
            .id(SharedString::from(format!("pp-step-card-{}", step.uid)))
            .w(px(164.))
            .flex_none()
            .min_h(px(74.))
            .p(px(10.))
            .rounded(px(CONTROL_RADIUS))
            .border_1()
            .border_color(if selected {
                color
            } else {
                theme::alpha(color, 0.34)
            })
            .bg(if selected {
                theme::alpha(color, 0.14)
            } else {
                theme::moon()
            })
            .when(!step.enabled, |el| el.opacity(0.45))
            .hover(|s| s.bg(theme::alpha(color, if selected { 0.16 } else { 0.08 })))
            .flex()
            .flex_col()
            .gap(px(4.))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.sync_steps_from_inputs(cx);
                this.selected_step = Some(idx);
                this.rebuild_param_inputs(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .font_family(widgets::MONO)
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color)
                            .child(format!("{:02}", idx + 1)),
                    )
                    .child(
                        div()
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(theme::alpha(color, 0.14))
                            .text_size(px(10.))
                            .text_color(color)
                            .child(if step.enabled {
                                badge
                            } else {
                                tr!("已停用", "已停用", "Off").to_owned()
                            }),
                    ),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::ink())
                    .child(title),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(11.))
                    .text_color(theme::ink_3())
                    .child(param_brief),
            )
            .into_any_element()
    }

    /// 单层步骤参数检查器：按 `PipelineStepCatalogItem::params` 动态生成通用控件，无裸 JSON。
    fn render_step_inspector(&self, cx: &Context<Self>) -> Div {
        let Some(idx) = self.selected_step else {
            return div()
                .p(px(16.))
                .rounded(px(CONTAINER_RADIUS))
                .border_1()
                .border_color(theme::rule())
                .bg(theme::wash())
                .text_size(px(12.5))
                .text_color(theme::ink_3())
                .child(tr!(
                    "点击上方流水线中的步骤以查看或调整参数",
                    "點擊上方流水線中的步驟以檢視或調整參數",
                    "Select a step above to configure its parameters"
                ));
        };
        let Some(step) = self.steps.get(idx) else {
            return div();
        };
        let item = self.catalog_item(&step.processor, &step.action);
        let title = item
            .map(|c| crate::i18n::plugin(&c.title, &c.title_i18n).to_owned())
            .unwrap_or_else(|| step.action.clone());
        let desc = item
            .map(|c| crate::i18n::plugin(&c.description, &c.description_i18n).to_owned())
            .unwrap_or_default();
        let source_engine = if step.processor == PROCESSOR_LOSSLESS {
            tr!(
                "内置无损处理引擎",
                "內建無損處理引擎",
                "Built-in Lossless Engine"
            )
            .to_owned()
        } else if step.processor == PROCESSOR_TRANSCODE {
            tr!(
                "内置 GPU 硬件编码",
                "內建 GPU 硬體編碼",
                "Built-in GPU Transcoder"
            )
            .to_owned()
        } else if let Some(name) = item.and_then(|c| c.plugin_name.as_deref()) {
            tr_format!(
                "插件处理器 · {name}",
                "外掛處理器 · {name}",
                "Plugin processor · {name}"
            )
        } else {
            tr!(
                "已缺失的插件步骤（可停用或移除）",
                "已遺失的外掛步驟（可停用或移除）",
                "Missing plugin step (disable or remove)"
            )
            .to_owned()
        };
        let color = step_accent_color(step, item);
        let can_left = idx > 0;
        let can_right = idx + 1 < self.steps.len();
        let can_remove = self.steps.len() > 1;
        let enabled = step.enabled;

        let header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .pb(px(10.))
            .border_b_1()
            .border_color(theme::rule())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .font_family(widgets::MONO)
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(color)
                                    .child(format!("{:02}", idx + 1)),
                            )
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink())
                                    .child(title),
                            )
                            .child(
                                div()
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .bg(theme::alpha(color, 0.12))
                                    .text_size(px(11.))
                                    .text_color(color)
                                    .child(source_engine),
                            ),
                    )
                    .when(!desc.is_empty(), |col| {
                        col.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme::ink_3())
                                .child(desc),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        Button::new(
                            "pp-step-toggle",
                            if enabled {
                                tr!("停用", "停用", "Disable")
                            } else {
                                tr!("启用", "啟用", "Enable")
                            },
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(s) = this.steps.get_mut(idx) {
                                s.enabled = !s.enabled;
                                this.dirty = true;
                                cx.notify();
                            }
                        })),
                    )
                    .child(
                        Button::new("pp-step-left", "←", Kind::Secondary)
                            .size(Size::Small)
                            .disabled(!can_left)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if idx > 0 && idx < this.steps.len() {
                                    this.sync_steps_from_inputs(cx);
                                    this.steps.swap(idx - 1, idx);
                                    this.selected_step = Some(idx - 1);
                                    this.dirty = true;
                                    this.rebuild_param_inputs(window, cx);
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("pp-step-right", "→", Kind::Secondary)
                            .size(Size::Small)
                            .disabled(!can_right)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if idx + 1 < this.steps.len() {
                                    this.sync_steps_from_inputs(cx);
                                    this.steps.swap(idx, idx + 1);
                                    this.selected_step = Some(idx + 1);
                                    this.dirty = true;
                                    this.rebuild_param_inputs(window, cx);
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("pp-step-remove", tr!("移除", "移除", "Remove"), Kind::Text)
                            .size(Size::Small)
                            .disabled(!can_remove)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.steps.len() > 1 && idx < this.steps.len() {
                                    this.steps.remove(idx);
                                    this.selected_step = Some(idx.min(this.steps.len() - 1));
                                    this.dirty = true;
                                    this.rebuild_param_inputs(window, cx);
                                    cx.notify();
                                }
                            })),
                    ),
            );

        let mut param_rows: Vec<AnyElement> = Vec::new();
        if let Some(item) = item {
            for param in &item.params {
                // 当 rate_control 不是 target_size 时自动隐藏 target_size_mb，保持界面简洁
                if step.processor == PROCESSOR_TRANSCODE
                    && step.action == "hw-encode"
                    && param.key() == "target_size_mb"
                    && step
                        .params
                        .get("rate_control")
                        .and_then(serde_json::Value::as_str)
                        != Some("target_size")
                {
                    continue;
                }
                param_rows.push(self.render_param_control(idx, step, param, cx));
            }
        }
        // 拼接步骤提供额外的分段文件追加器
        if step.processor == PROCESSOR_LOSSLESS && step.action == "concat" {
            param_rows.push(self.render_concat_segments_control(idx, step, cx));
        }

        if param_rows.is_empty() {
            param_rows.push(
                div()
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .child(tr!(
                        "该步骤无需额外参数，按默认配置执行",
                        "該步驟無需額外參數，按預設設定執行",
                        "No extra parameters required for this step"
                    ))
                    .into_any_element(),
            );
        }

        div()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(header)
            .child(div().flex().flex_col().gap(px(12.)).children(param_rows))
    }

    fn render_param_control(
        &self,
        step_idx: usize,
        step: &PipelineStep,
        param: &PostprocessParamSpec,
        cx: &Context<Self>,
    ) -> AnyElement {
        match param {
            PostprocessParamSpec::Select {
                key,
                label,
                label_i18n,
                options,
                default,
            } => {
                let current = step
                    .params
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(default);
                let title = crate::i18n::plugin(label, label_i18n).to_owned();
                let chips: Vec<AnyElement> = options
                    .iter()
                    .map(|opt| {
                        let selected = current == opt.value;
                        let key_owned = key.clone();
                        let val_owned = opt.value.clone();
                        let opt_label = crate::i18n::plugin(&opt.label, &opt.label_i18n).to_owned();
                        widgets::chip(
                            SharedString::from(format!("pp-param-{step_idx}-{key}-{}", opt.value)),
                            opt_label,
                            selected,
                            Toward::Left,
                            cx.listener(move |this, _, _, cx| {
                                if let Some(s) = this.steps.get_mut(step_idx) {
                                    s.params.insert(
                                        key_owned.clone(),
                                        serde_json::Value::String(val_owned.clone()),
                                    );
                                    this.dirty = true;
                                    cx.notify();
                                }
                            }),
                        )
                        .into_any_element()
                    })
                    .collect();
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink_2())
                            .child(title),
                    )
                    .child(div().flex().flex_wrap().gap(px(6.)).children(chips))
                    .into_any_element()
            }
            PostprocessParamSpec::Bool {
                key,
                label,
                label_i18n,
                default,
            } => {
                let value = step
                    .params
                    .get(key)
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(*default);
                let title = crate::i18n::plugin(label, label_i18n).to_owned();
                let key_on = key.clone();
                let key_off = key.clone();
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme::ink_2())
                            .child(title),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(widgets::chip(
                                SharedString::from(format!("pp-bool-on-{step_idx}-{key}")),
                                tr!("开启", "開啟", "On"),
                                value,
                                Toward::Left,
                                cx.listener(move |this, _, _, cx| {
                                    if let Some(s) = this.steps.get_mut(step_idx) {
                                        s.params
                                            .insert(key_on.clone(), serde_json::Value::Bool(true));
                                        this.dirty = true;
                                        cx.notify();
                                    }
                                }),
                            ))
                            .child(widgets::chip(
                                SharedString::from(format!("pp-bool-off-{step_idx}-{key}")),
                                tr!("关闭", "關閉", "Off"),
                                !value,
                                Toward::Left,
                                cx.listener(move |this, _, _, cx| {
                                    if let Some(s) = this.steps.get_mut(step_idx) {
                                        s.params.insert(
                                            key_off.clone(),
                                            serde_json::Value::Bool(false),
                                        );
                                        this.dirty = true;
                                        cx.notify();
                                    }
                                }),
                            )),
                    )
                    .into_any_element()
            }
            PostprocessParamSpec::Int {
                key,
                label,
                label_i18n,
                default,
                min,
                max,
                step: delta,
            } => {
                let value = step
                    .params
                    .get(key)
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(*default);
                let step_delta = delta.unwrap_or(1).max(1);
                let min_v = min.unwrap_or(i64::MIN);
                let max_v = max.unwrap_or(i64::MAX);
                let title = crate::i18n::plugin(label, label_i18n).to_owned();
                let k_dec = key.clone();
                let k_inc = key.clone();
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme::ink_2())
                            .child(title),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Button::new(
                                    SharedString::from(format!("pp-int-dec-{step_idx}-{key}")),
                                    "−",
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .disabled(value <= min_v)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        if let Some(s) = this.steps.get_mut(step_idx) {
                                            let next = (value.saturating_sub(step_delta))
                                                .clamp(min_v, max_v);
                                            s.params.insert(
                                                k_dec.clone(),
                                                serde_json::Value::from(next),
                                            );
                                            this.dirty = true;
                                            cx.notify();
                                        }
                                    },
                                )),
                            )
                            .child(
                                div()
                                    .min_w(px(64.))
                                    .text_center()
                                    .font_family(widgets::MONO)
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::ink())
                                    .child(value.to_string()),
                            )
                            .child(
                                Button::new(
                                    SharedString::from(format!("pp-int-inc-{step_idx}-{key}")),
                                    "+",
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .disabled(value >= max_v)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        if let Some(s) = this.steps.get_mut(step_idx) {
                                            let next = (value.saturating_add(step_delta))
                                                .clamp(min_v, max_v);
                                            s.params.insert(
                                                k_inc.clone(),
                                                serde_json::Value::from(next),
                                            );
                                            this.dirty = true;
                                            cx.notify();
                                        }
                                    },
                                )),
                            ),
                    )
                    .into_any_element()
            }
            PostprocessParamSpec::Float {
                key,
                label,
                label_i18n,
                default,
                min,
                max,
                step: delta,
            } => {
                let value = step
                    .params
                    .get(key)
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(default.get());
                let step_delta = delta.map_or(0.1_f64, |d| d.get()).max(0.01_f64);
                let min_v = min.map_or(f64::MIN, |m| m.get());
                let max_v = max.map_or(f64::MAX, |m| m.get());
                let title = crate::i18n::plugin(label, label_i18n).to_owned();
                let k_dec = key.clone();
                let k_inc = key.clone();
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme::ink_2())
                            .child(title),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Button::new(
                                    SharedString::from(format!("pp-flt-dec-{step_idx}-{key}")),
                                    "−",
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        if let Some(s) = this.steps.get_mut(step_idx) {
                                            let next =
                                                ((value - step_delta) * 100.0).round() / 100.0;
                                            let clamped = next.clamp(min_v, max_v);
                                            if let Some(num) = serde_json::Number::from_f64(clamped)
                                            {
                                                s.params.insert(
                                                    k_dec.clone(),
                                                    serde_json::Value::Number(num),
                                                );
                                                this.dirty = true;
                                                cx.notify();
                                            }
                                        }
                                    },
                                )),
                            )
                            .child(
                                div()
                                    .min_w(px(64.))
                                    .text_center()
                                    .font_family(widgets::MONO)
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::ink())
                                    .child(format!("{value:.2}")),
                            )
                            .child(
                                Button::new(
                                    SharedString::from(format!("pp-flt-inc-{step_idx}-{key}")),
                                    "+",
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        if let Some(s) = this.steps.get_mut(step_idx) {
                                            let next =
                                                ((value + step_delta) * 100.0).round() / 100.0;
                                            let clamped = next.clamp(min_v, max_v);
                                            if let Some(num) = serde_json::Number::from_f64(clamped)
                                            {
                                                s.params.insert(
                                                    k_inc.clone(),
                                                    serde_json::Value::Number(num),
                                                );
                                                this.dirty = true;
                                                cx.notify();
                                            }
                                        }
                                    },
                                )),
                            ),
                    )
                    .into_any_element()
            }
            PostprocessParamSpec::String {
                key,
                label,
                label_i18n,
                ..
            } => {
                let title = crate::i18n::plugin(label, label_i18n).to_owned();
                let is_path_field = key.ends_with("_path") || key == "path";
                let key_for_browse = key.clone();
                let input_el: AnyElement = if let Some(input) = self.param_text_inputs.get(key) {
                    div()
                        .flex_1()
                        .min_w_0()
                        .h(px(32.))
                        .px(px(10.))
                        .rounded(px(CONTROL_RADIUS))
                        .border_1()
                        .border_color(theme::outline())
                        .bg(theme::sunken())
                        .flex()
                        .items_center()
                        .child(Input::new(input).appearance(false))
                        .into_any_element()
                } else {
                    div().flex_1().into_any_element()
                };

                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink_2())
                            .child(title),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(input_el)
                            .when(is_path_field, |row| {
                                row.child(
                                    Button::new(
                                        SharedString::from(format!("pp-browse-{step_idx}-{key}")),
                                        tr!("选择文件…", "選擇檔案…", "Browse…"),
                                        Kind::Secondary,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(
                                        move |this, _, window, cx| {
                                            this.pick_param_file(
                                                step_idx,
                                                key_for_browse.clone(),
                                                window,
                                                cx,
                                            );
                                        },
                                    )),
                                )
                            }),
                    )
                    .into_any_element()
            }
        }
    }

    fn pick_param_file(
        &mut self,
        step_idx: usize,
        key: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr!("选择输入文件", "選擇輸入檔案", "Choose file").into()),
        });
        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(mut paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.pop() else {
                return;
            };
            let text = path.to_string_lossy().into_owned();
            let _ = window_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    if let Some(s) = this.steps.get_mut(step_idx) {
                        s.params
                            .insert(key.clone(), serde_json::Value::String(text.clone()));
                        if s.processor == PROCESSOR_LOSSLESS && s.action == "mux-external" {
                            if key == "subtitle_path" {
                                this.external_subtitle_path = Some(path.clone());
                            } else if key == "audio_path" {
                                this.external_audio_path = Some(path.clone());
                            }
                        }
                        this.dirty = true;
                    }
                    if let Some(input) = this.param_text_inputs.get(&key).cloned() {
                        input.update(cx, |state, cx| {
                            state.set_value(text, window, cx);
                        });
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn render_concat_segments_control(
        &self,
        step_idx: usize,
        step: &PipelineStep,
        cx: &Context<Self>,
    ) -> AnyElement {
        let extras: Vec<String> = step
            .params
            .get("inputs")
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        let rows: Vec<AnyElement> = extras
            .iter()
            .enumerate()
            .map(|(i, path)| {
                let display = std::path::Path::new(path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(path)
                    .to_owned();
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::moon())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(theme::ink())
                            .child(format!("{}. {display}", i + 2)),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("pp-concat-rm-{step_idx}-{i}")))
                            .px(px(6.))
                            .rounded(px(5.))
                            .text_size(px(11.))
                            .text_color(theme::ink_3())
                            .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(s) = this.steps.get_mut(step_idx)
                                    && let Some(serde_json::Value::Array(arr)) =
                                        s.params.get_mut("inputs")
                                    && i < arr.len()
                                {
                                    arr.remove(i);
                                    this.dirty = true;
                                    cx.notify();
                                }
                            }))
                            .child("×"),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink_2())
                            .child(tr!(
                                "后续拼接分段（排在主输入文件之后）",
                                "後續拼接分段（排在主輸入檔案之後）",
                                "Additional segments (appended after source)"
                            )),
                    )
                    .child(
                        Button::new(
                            "pp-concat-add",
                            tr!("+ 添加分段…", "+ 新增分段…", "+ Add segments…"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |_this, _, _, cx| {
                            let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                                files: true,
                                directories: false,
                                multiple: true,
                                prompt: Some(
                                    tr!(
                                        "选择要拼接的媒体分段",
                                        "選擇要拼接的媒體分段",
                                        "Choose segments to concat"
                                    )
                                    .into(),
                                ),
                            });
                            cx.spawn(async move |this, cx| {
                                let Ok(Ok(Some(paths))) = rx.await else {
                                    return;
                                };
                                let _ = this.update(cx, |this, cx| {
                                    if let Some(s) = this.steps.get_mut(step_idx) {
                                        let entry =
                                            s.params.entry("inputs".to_owned()).or_insert_with(
                                                || serde_json::Value::Array(Vec::new()),
                                            );
                                        if let serde_json::Value::Array(arr) = entry {
                                            for p in paths {
                                                arr.push(serde_json::Value::String(
                                                    p.to_string_lossy().into_owned(),
                                                ));
                                            }
                                        }
                                        this.dirty = true;
                                        cx.notify();
                                    }
                                });
                            })
                            .detach();
                        })),
                    ),
            )
            .children(rows)
            .into_any_element()
    }

    /// 底部动作栏：输出目录、只读提示、`另存为新预设` 与主按钮 `开始处理`。
    fn render_bottom_bar(&self, cx: &Context<Self>) -> Div {
        let dir_label = match &self.output_dir {
            Some(dir) => format::path(dir, self.home.as_deref()),
            None => tr!(
                "与源文件同目录",
                "與來源檔案同目錄",
                "Same folder as source"
            )
            .to_owned(),
        };
        let has_source = self.source_path.is_some();

        div()
            .pt(px(10.))
            .border_t_1()
            .border_color(theme::rule())
            .flex()
            .flex_wrap()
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
                            .id("pp-pick-output-dir")
                            .px(px(10.))
                            .py(px(5.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(theme::rule())
                            .bg(theme::wash())
                            .hover(|s| s.bg(theme::hover()))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(11.5))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| this.pick_output_dir(cx)))
                            .child(div().text_color(theme::ink_3()).child(tr!(
                                "输出位置：",
                                "輸出位置：",
                                "Output:"
                            )))
                            .child(div().text_color(theme::ink_2()).child(dir_label)),
                    )
                    .when(self.output_dir.is_some(), |row| {
                        row.child(
                            div()
                                .id("pp-reset-output-dir")
                                .text_size(px(11.5))
                                .text_color(theme::ink_3())
                                .hover(|s| s.text_color(theme::ink()))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.output_dir = None;
                                    cx.notify();
                                }))
                                .child(tr!("恢复默认", "恢復預設", "Default")),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme::ink_3())
                            .child(tr!(
                                "原文件只读保留",
                                "原檔案唯讀保留",
                                "Source file kept read-only"
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        Button::new(
                            "pp-save-as-preset",
                            tr!("另存为新预设", "另存為新預設", "Save as new preset"),
                            Kind::Secondary,
                        )
                        .size(Size::Regular)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.save_current_preset(true, window, cx);
                        })),
                    )
                    .child(if has_source {
                        Button::new(
                            "pp-start-processing",
                            tr!("开始处理", "開始處理", "Start processing"),
                            Kind::Primary,
                        )
                        .size(Size::Regular)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.start_processing(cx);
                        }))
                    } else {
                        Button::new(
                            "pp-pick-and-run",
                            tr!("选择媒体文件…", "選擇媒體檔案…", "Choose media file…"),
                            Kind::Primary,
                        )
                        .size(Size::Regular)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.pick_source_file(window, cx);
                        }))
                    }),
            )
    }

    /// 真实浮动下拉菜单覆盖层（透明全屏遮罩 + 浮层卡片，不被任何滚动容器裁剪）。
    fn render_floating_overlay(&self, cx: &Context<Self>) -> AnyElement {
        let menu_card = match self.open_menu {
            OpenMenu::None => return div().into_any_element(),
            OpenMenu::AutoTrigger => self.render_auto_trigger_menu(cx),
            OpenMenu::AddStep => self.render_add_step_menu(cx),
            OpenMenu::SwitchFile => self.render_switch_file_menu(cx),
        };

        div()
            .id("pp-menu-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .bg(theme::alpha(gpui_kit::black(), 0.25))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.open_menu = OpenMenu::None;
                    cx.notify();
                }),
            )
            .child(menu_card)
            .into_any_element()
    }

    fn place_toolbox_dropdown(
        &self,
        key: &str,
        menu_width: f32,
        est_height: f32,
        align: widgets::DropdownAlign,
        fallback_left: f32,
        fallback_top: f32,
    ) -> widgets::DropdownPlacement {
        if let Some((rect, (vw, vh))) = self.anchors.get_local(key, "toolbox-root") {
            widgets::compute_dropdown_placement(rect, vw, vh, menu_width, est_height, align, 0.0)
        } else {
            widgets::DropdownPlacement {
                left: fallback_left,
                top: Some(fallback_top),
                bottom: None,
                width: menu_width,
                max_height: est_height.max(360.0),
                drop_up: false,
            }
        }
    }

    fn render_auto_trigger_menu(&self, cx: &Context<Self>) -> AnyElement {
        let choices = [
            (
                AutoTriggerRule::Manual,
                tr!("不自动触发", "不自動觸發", "Manual only"),
                tr!(
                    "仅在主动选择或一键套用时执行",
                    "僅在主動選擇或一鍵套用時執行",
                    "Run only when selected manually"
                ),
            ),
            (
                AutoTriggerRule::WebmAv1,
                tr!(
                    "WebM·AV1 视频自动执行",
                    "WebM·AV1 影片自動執行",
                    "Auto on WebM / AV1 video"
                ),
                tr!(
                    "下载完成 WebM 容器或 AV1/VP9 视频后自动入队",
                    "下載完成 WebM 容器或 AV1/VP9 影片後自動入佇列",
                    "Automatically enqueue finished WebM / AV1 / VP9 videos"
                ),
            ),
            (
                AutoTriggerRule::AllVideo,
                tr!("所有视频自动执行", "所有影片自動執行", "Auto on all videos"),
                tr!(
                    "所有下载完成的视频文件自动进入此流水线",
                    "所有下載完成的影片檔案自動進入此流水線",
                    "Automatically process every completed video download"
                ),
            ),
            (
                AutoTriggerRule::ByCategory {
                    category: "audio".to_owned(),
                },
                tr!(
                    "按分类自动执行：音频",
                    "按分類自動執行：音訊",
                    "Auto by category: Audio"
                ),
                tr!(
                    "下载完成的音频文件自动进入此流水线",
                    "下載完成的音訊檔案自動進入此流水線",
                    "Automatically process completed audio downloads"
                ),
            ),
        ];

        let rows: Vec<AnyElement> = choices
            .into_iter()
            .enumerate()
            .map(|(i, (rule, title, desc))| {
                let selected = self.auto_trigger == rule;
                div()
                    .id(SharedString::from(format!("pp-trigger-opt-{i}")))
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(8.))
                    .bg(if selected {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme::hover()))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.auto_trigger = rule.clone();
                        this.dirty = true;
                        this.open_menu = OpenMenu::None;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(if selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if selected {
                                        theme::accent()
                                    } else {
                                        theme::ink()
                                    })
                                    .child(title),
                            )
                            .when(selected, |r| {
                                r.child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme::accent())
                                        .child("✓"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::ink_3())
                            .child(desc),
                    )
                    .into_any_element()
            })
            .collect();

        let placement = self.place_toolbox_dropdown(
            "pp-auto-trigger-btn",
            320.0,
            250.0,
            widgets::DropdownAlign::End,
            680.0,
            56.0,
        );
        widgets::apply_dropdown_placement(
            div()
                .p(px(8.))
                .rounded(px(CONTAINER_RADIUS))
                .border_1()
                .border_color(theme::outline())
                .bg(theme::moon())
                .flex()
                .flex_col()
                .gap(px(4.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .children(rows),
            placement,
        )
        .into_any_element()
    }

    fn render_add_step_menu(&self, cx: &Context<Self>) -> AnyElement {
        let lossless: Vec<&PipelineStepCatalogItem> = self
            .catalog
            .iter()
            .filter(|c| c.group == PipelineStepGroup::Lossless)
            .collect();
        let transcode: Vec<&PipelineStepCatalogItem> = self
            .catalog
            .iter()
            .filter(|c| c.group == PipelineStepGroup::Transcode)
            .collect();
        let plugins: Vec<&PipelineStepCatalogItem> = self
            .catalog
            .iter()
            .filter(|c| c.group == PipelineStepGroup::Plugin)
            .collect();

        let mut sections: Vec<AnyElement> = Vec::new();
        sections.push(self.render_catalog_group(
            tr!("内置无损处理", "內建無損處理", "Built-in Lossless"),
            theme::accent(),
            &lossless,
            cx,
        ));
        sections.push(self.render_catalog_group(
            tr!("GPU 硬件编码", "GPU 硬體編碼", "GPU Hardware Encoding"),
            theme::warn(),
            &transcode,
            cx,
        ));

        if plugins.is_empty() {
            sections.push(
                div()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(theme::rule())
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .px(px(8.))
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::proc())
                            .child(tr!(
                                "已安装后处理插件",
                                "已安裝後處理外掛",
                                "Installed Post-Processing Plugins"
                            )),
                    )
                    .child(
                        div()
                            .px(px(8.))
                            .py(px(6.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme::ink_3())
                                    .child(tr!(
                                        "尚未安装支持媒体后处理的插件",
                                        "尚未安裝支援媒體後處理的外掛",
                                        "No post-processing plugins installed"
                                    )),
                            )
                            .child(
                                Button::new(
                                    "pp-goto-plugins",
                                    tr!(
                                        "前往插件市场扩展…",
                                        "前往外掛市場擴充…",
                                        "Browse plugins…"
                                    ),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.open_menu = OpenMenu::None;
                                        cx.emit(ToolboxEvent::OpenPlugins);
                                    },
                                )),
                            ),
                    )
                    .into_any_element(),
            );
        } else {
            sections.push(self.render_catalog_group(
                tr!(
                    "已安装后处理插件",
                    "已安裝後處理外掛",
                    "Installed Post-Processing Plugins"
                ),
                theme::proc(),
                &plugins,
                cx,
            ));
        }

        let placement = self.place_toolbox_dropdown(
            "pp-add-step-trigger",
            400.0,
            460.0,
            widgets::DropdownAlign::Start,
            300.0,
            140.0,
        );
        widgets::apply_dropdown_placement(
            div()
                .p(px(10.))
                .rounded(px(CONTAINER_RADIUS))
                .border_1()
                .border_color(theme::outline())
                .bg(theme::moon())
                .flex()
                .flex_col()
                .gap(px(10.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px(px(6.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::ink())
                                .child(tr!(
                                    "向流水线追加步骤",
                                    "向流水線追加步驟",
                                    "Add step to pipeline"
                                )),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::ink_3())
                                .child(tr!(
                                    "支持任意顺序串联",
                                    "支援任意順序串聯",
                                    "Chain in any order"
                                )),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scrollbar()
                        .id("pp-add-step-menu-scroll")
                        .child(div().flex().flex_col().gap(px(10.)).children(sections)),
                ),
            placement,
        )
        .into_any_element()
    }

    fn render_catalog_group(
        &self,
        group_title: &'static str,
        color: Hsla,
        items: &[&PipelineStepCatalogItem],
        cx: &Context<Self>,
    ) -> AnyElement {
        let rows: Vec<AnyElement> = items
            .iter()
            .map(|item| {
                let item_owned = (*item).clone();
                let title = crate::i18n::plugin(&item.title, &item.title_i18n).to_owned();
                let desc =
                    crate::i18n::plugin(&item.description, &item.description_i18n).to_owned();
                let badge = crate::i18n::plugin(&item.badge, &item.badge_i18n).to_owned();
                div()
                    .id(SharedString::from(format!(
                        "pp-cat-{}-{}",
                        item.processor, item.action
                    )))
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(8.))
                    .hover(|s| s.bg(theme::hover()))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.sync_steps_from_inputs(cx);
                        let uid = this.alloc_step_uid();
                        this.steps.push(item_owned.instantiate(uid));
                        this.selected_step = Some(this.steps.len() - 1);
                        this.dirty = true;
                        this.open_menu = OpenMenu::None;
                        this.rebuild_param_inputs(window, cx);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::ink())
                                    .child(title),
                            )
                            .child(
                                div()
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(theme::alpha(color, 0.14))
                                    .text_size(px(10.))
                                    .text_color(color)
                                    .child(badge),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::ink_3())
                            .child(desc),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .px(px(8.))
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(color)
                    .child(group_title),
            )
            .children(rows)
            .into_any_element()
    }

    fn render_switch_file_menu(&self, cx: &Context<Self>) -> AnyElement {
        let completed = self.completed_media_tasks(cx);
        let task_rows: Vec<AnyElement> = completed
            .into_iter()
            .map(|(tid, title, path)| {
                let fname = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("media")
                    .to_owned();
                div()
                    .id(SharedString::from(format!("pp-pick-task-{}", tid.0)))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(8.))
                    .hover(|s| s.bg(theme::hover()))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.load_source(path.clone(), Some(tid), window, cx);
                    }))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink())
                            .child(title),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(theme::ink_3())
                            .child(fname),
                    )
                    .into_any_element()
            })
            .collect();

        let placement = self.place_toolbox_dropdown(
            "pp-switch-file-trigger",
            340.0,
            340.0,
            widgets::DropdownAlign::End,
            620.0,
            108.0,
        );
        widgets::apply_dropdown_placement(
            div()
                .p(px(8.))
                .rounded(px(CONTAINER_RADIUS))
                .border_1()
                .border_color(theme::outline())
                .bg(theme::moon())
                .flex()
                .flex_col()
                .gap(px(6.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id("pp-menu-pick-local")
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(8.))
                        .bg(theme::alpha(theme::accent(), 0.1))
                        .hover(|s| s.bg(theme::alpha(theme::accent(), 0.18)))
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::accent())
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.pick_source_file(window, cx);
                        }))
                        .child(tr!(
                            "从本机选择视频或音频文件…",
                            "從本機選擇影片或音訊檔案…",
                            "Choose local video or audio file…"
                        )),
                )
                .when(!task_rows.is_empty(), |menu| {
                    menu.child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .pt(px(6.))
                            .border_t_1()
                            .border_color(theme::rule())
                            .overflow_y_scrollbar()
                            .id("pp-switch-file-scroll")
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .px(px(8.))
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme::ink_3())
                                            .child(tr!(
                                                "已完成音视频任务",
                                                "已完成音視訊任務",
                                                "Completed media downloads"
                                            )),
                                    )
                                    .children(task_rows),
                            ),
                    )
                }),
            placement,
        )
        .into_any_element()
    }

    fn fallback_output_hint(&self) -> String {
        let ext = self
            .steps
            .iter()
            .rev()
            .find(|s| s.enabled)
            .and_then(|s| {
                if let Some(c) = s
                    .params
                    .get("container")
                    .and_then(serde_json::Value::as_str)
                {
                    return Some(c.to_owned());
                }
                if let Some(f) = s.params.get("format").and_then(serde_json::Value::as_str)
                    && f != "auto"
                {
                    return Some(f.to_owned());
                }
                self.catalog_item(&s.processor, &s.action)
                    .and_then(|c| c.output_ext.clone())
            })
            .unwrap_or_else(|| "mp4".to_owned());
        format!("*.{ext}")
    }
}

fn render_pipe_arrow() -> AnyElement {
    div()
        .flex_none()
        .px(px(2.))
        .text_size(px(14.))
        .text_color(theme::ink_3())
        .child("→")
        .into_any_element()
}

fn step_accent_color(step: &PipelineStep, item: Option<&PipelineStepCatalogItem>) -> Hsla {
    if step.processor == PROCESSOR_LOSSLESS {
        theme::accent()
    } else if step.processor == PROCESSOR_TRANSCODE {
        theme::warn()
    } else if item.is_some_and(|c| c.lossless) {
        theme::accent()
    } else {
        theme::proc()
    }
}

fn summarize_step_params(step: &PipelineStep, item: Option<&PipelineStepCatalogItem>) -> String {
    if let Some(item) = item {
        let mut parts = Vec::new();
        for p in item.params.iter().take(2) {
            match p {
                PostprocessParamSpec::Select {
                    key,
                    options,
                    default,
                    ..
                } => {
                    let val = step
                        .params
                        .get(key)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(default);
                    if let Some(opt) = options.iter().find(|o| o.value == val) {
                        parts.push(crate::i18n::plugin(&opt.label, &opt.label_i18n).to_owned());
                    }
                }
                PostprocessParamSpec::Int { key, default, .. } => {
                    if step.processor == PROCESSOR_TRANSCODE
                        && key == "target_size_mb"
                        && step
                            .params
                            .get("rate_control")
                            .and_then(serde_json::Value::as_str)
                            != Some("target_size")
                    {
                        continue;
                    }
                    let v = step
                        .params
                        .get(key)
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(*default);
                    parts.push(format!("{v}"));
                }
                PostprocessParamSpec::Bool {
                    key,
                    label,
                    label_i18n,
                    default,
                } => {
                    let on = step
                        .params
                        .get(key)
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(*default);
                    if on && parts.is_empty() {
                        parts.push(crate::i18n::plugin(label, label_i18n).to_owned());
                    }
                }
                PostprocessParamSpec::Float { key, default, .. } => {
                    let v = step
                        .params
                        .get(key)
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or(default.get());
                    parts.push(format!("{v:.1}"));
                }
                PostprocessParamSpec::String { key, .. } => {
                    if let Some(s) = step
                        .params
                        .get(key)
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        let short = std::path::Path::new(s)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or(s);
                        parts.push(short.to_owned());
                    }
                }
            }
        }
        if !parts.is_empty() {
            return parts.join(" · ");
        }
    }
    tr!("默认参数", "預設參數", "Default").to_owned()
}
