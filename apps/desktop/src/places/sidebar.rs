//! 「位置」原生功能区布局：固定三组左栏（常用 / 账户 / 最近打开，绝不展开目录树）+ 右侧面包屑舞台 + 两阶段整体下载确认框。

use std::collections::BTreeSet;
use std::path::PathBuf;

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement as _, MouseButton,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use solen_app::{
    BulkDownloadSummary, PinnedPlace, PlaceAccountRow, PluginAccountState, RecentPlace,
};

use super::dataset::{BreadcrumbTarget, DatasetBody, DatasetHost, DatasetState};
use super::image_cache::render_glyph;
use super::{PlacesEvent, PlacesSelection, PlacesState};
use crate::widgets::{
    self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, KEY_RADIUS, Kind, Size, Toward,
};
use crate::{format, theme};

/// 双栏模式下「位置」左栏固定宽度（对齐设计稿 `.side.tree { width: 270px }`）。
const PLACES_SIDEBAR_WIDTH: f32 = 276.;

/// 两阶段整体下载（文件夹递归 / 频道筛选结果）的确认面板状态。
#[derive(Debug, Clone)]
pub enum BulkModalState {
    /// 阶段一：正在按游标遍历统计文件总数与合计大小（未写入任务库，随时可取消）。
    Preparing { req_seq: u64 },
    /// 阶段一完成：展示统计摘要，等待用户确认目标保存目录并开始入队。
    Ready {
        summary: BulkDownloadSummary,
        folder: Option<PathBuf>,
    },
    /// 阶段二：正在分批解析并原子入队（中途取消不残留未确认半批）。
    Confirming {
        req_seq: u64,
        source_title: String,
        file_count: usize,
    },
    /// 统计或入队失败提示。
    Failed { message: String },
}

impl PlacesState {
    /// 渲染完整的「位置」顶层功能区（支持双栏与窄窗单栏自动切换）。
    pub fn render_places_workspace(
        &mut self,
        single: bool,
        done_names: &BTreeSet<String>,
        cx: &mut Context<Self>,
    ) -> Div {
        let content = if single {
            if self.single_viewing_stage && self.stage_dataset.is_some() {
                self.render_places_stage(true, done_names, cx)
            } else {
                self.render_places_sidebar(None, true, cx)
            }
        } else {
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .child(self.render_places_sidebar(Some(PLACES_SIDEBAR_WIDTH), false, cx))
                .child(self.render_places_stage(false, done_names, cx))
        };

        div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .child(content)
    }

    /// 渲染位置左栏：严格只有「常用」「账户」「最近打开」三组 + 底部账户统计与管理联动。
    fn render_places_sidebar(
        &self,
        fixed_width: Option<f32>,
        single: bool,
        cx: &Context<Self>,
    ) -> Div {
        let mut groups: Vec<AnyElement> = Vec::new();

        // 1. 常用（Pinned）
        let has_pins = !self.sidebar.pinned.is_empty();
        let editing = self.editing_pins;
        groups.push(
            div()
                .mt(px(2.))
                .mx(px(4.))
                .mb(px(2.))
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(11.5))
                .text_color(theme::ink_3())
                .child(tr!("常用", "常用", "Pinned"))
                .when(has_pins, |hdr| {
                    hdr.child(
                        div()
                            .id("places-edit-pins")
                            .text_color(if editing {
                                theme::accent()
                            } else {
                                theme::ink_2()
                            })
                            .hover(|s| s.text_color(theme::ink()))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.editing_pins = !this.editing_pins;
                                cx.notify();
                            }))
                            .child(if editing {
                                tr!("完成", "完成", "Done")
                            } else {
                                tr!("编辑", "編輯", "Edit")
                            }),
                    )
                })
                .into_any_element(),
        );

        if self.sidebar.pinned.is_empty() {
            groups.push(
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .child(tr!(
                        "在目录或仓库点击「固定到常用」即可快速直达",
                        "在目錄或儲存庫按一下「釘選至常用」即可快速直達",
                        "Pin frequently used folders or repositories here"
                    ))
                    .into_any_element(),
            );
        } else {
            for pin in &self.sidebar.pinned {
                groups.push(self.render_pinned_sidebar_row(pin, single, cx));
            }
        }

        // 2. 账户（Accounts）
        groups.push(
            div()
                .mt(px(14.))
                .mx(px(4.))
                .mb(px(2.))
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(11.5))
                .text_color(theme::ink_3())
                .child(tr!("账户", "帳戶", "Accounts"))
                .child(
                    div()
                        .id("places-add-account")
                        .text_color(theme::ink_2())
                        .hover(|s| s.text_color(theme::ink()))
                        .cursor_pointer()
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(PlacesEvent::OpenPluginsForPlaces { add_account: true });
                        }))
                        .child(tr!("添加", "新增", "Add")),
                )
                .into_any_element(),
        );

        if self.sidebar.accounts.is_empty() {
            groups.push(
                div()
                    .mx(px(2.))
                    .p(px(12.))
                    .rounded(px(CONTROL_RADIUS))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::wash())
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(18.))
                            .text_color(theme::ink_2())
                            .child(tr!(
                                "尚未连接存储或列表账户",
                                "尚未連接儲存或清單帳戶",
                                "No storage or list accounts connected"
                            )),
                    )
                    .child(
                        Button::new(
                            "places-empty-connect",
                            tr!("连接账户…", "連接帳戶…", "Connect account…"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(PlacesEvent::OpenPluginsForPlaces { add_account: true });
                        })),
                    )
                    .into_any_element(),
            );
        } else {
            for (idx, acc) in self.sidebar.accounts.iter().enumerate() {
                groups.push(self.render_account_sidebar_row(idx, acc, single, cx));
            }
        }

        // 3. 最近打开（Recent，7 天后自动清理）
        if !self.sidebar.recent.is_empty() {
            groups.push(
                div()
                    .mt(px(14.))
                    .mx(px(4.))
                    .mb(px(2.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(11.5))
                    .text_color(theme::ink_3())
                    .child(tr!("最近打开", "最近開啟", "Recently opened"))
                    .child(tr!("7 天后清理", "7 天後清理", "7-day retention"))
                    .into_any_element(),
            );
            for rec in &self.sidebar.recent {
                groups.push(self.render_recent_sidebar_row(rec, single, cx));
            }
        }

        // 底栏统计与管理联动
        let account_count = self.sidebar.accounts.len();
        let distinct_plugins: BTreeSet<&str> = self
            .sidebar
            .accounts
            .iter()
            .map(|a| a.plugin_id.as_str())
            .collect();
        let plugin_count = distinct_plugins.len();

        let footer = div()
            .flex_none()
            .mt_auto()
            .pt(px(10.))
            .border_t_1()
            .border_color(theme::rule())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .text_size(px(12.))
            .text_color(theme::ink_3())
            .child(div().min_w_0().truncate().child(tr_format!(
                "{account_count} 个入口 · {plugin_count} 个插件",
                "{account_count} 個入口 · {plugin_count} 個外掛",
                "{account_count} entries · {plugin_count} plugins"
            )))
            .child(
                div()
                    .id("places-manage-plugins")
                    .flex_none()
                    .text_color(theme::ink_2())
                    .hover(|s| s.text_color(theme::ink()))
                    .cursor_pointer()
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(PlacesEvent::OpenPluginsForPlaces { add_account: false });
                    }))
                    .child(tr!("管理", "管理", "Manage")),
            );

        let mut side = div()
            .min_h_0()
            .pt(px(12.))
            .pb(px(14.))
            .pl(px(18.))
            .pr(px(if single { 18. } else { 14. }))
            .when(!single, |d| d.border_r_1().border_color(theme::rule()))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .children(groups)
                    .overflow_y_scrollbar()
                    .id("places-sidebar-scroll"),
            )
            .child(footer);

        side = match fixed_width {
            Some(w) => side.w(px(w)).flex_none(),
            None => side.flex_1().min_w_0(),
        };
        side
    }

    fn render_pinned_sidebar_row(
        &self,
        pin: &PinnedPlace,
        single: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let selected = self.selection == Some(PlacesSelection::Pinned(pin.id));
        let pin_clone = pin.clone();
        let pin_id = pin.id;
        let show_unpin = self.editing_pins;
        let subtitle = pin
            .subtitle
            .clone()
            .unwrap_or_else(|| self.plugin_display_name(&pin.plugin_id));
        let glyph_seed = pin.subtitle.as_deref().unwrap_or(&pin.plugin_id);

        let row = div()
            .id(SharedString::from(format!("places-pin-{pin_id}")))
            .group("pin-row")
            .h(px(46.))
            .px(px(10.))
            .rounded(px(CONTROL_RADIUS))
            .flex()
            .items_center()
            .gap(px(9.))
            .cursor_pointer()
            .key_context(widgets::CONTROL_CONTEXT)
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .on_click(cx.listener(move |this, _, window, cx| {
                if single {
                    this.single_viewing_stage = true;
                }
                this.open_pinned_place(&pin_clone, window, cx);
            }))
            .child(render_glyph(glyph_seed))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if selected {
                                theme::ink()
                            } else {
                                theme::ink_2()
                            })
                            .child(pin.title.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(theme::ink_3())
                            .child(subtitle),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("places-unpin-{pin_id}")))
                    .when(!show_unpin, |btn| {
                        btn.invisible().group_hover("pin-row", |s| s.visible())
                    })
                    .w(px(22.))
                    .h(px(22.))
                    .rounded(px(6.))
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.unpin_by_id(pin_id, cx);
                    }))
                    .child("×"),
            );

        let styled = if selected {
            widgets::lit(row, Toward::Right, theme::accent())
        } else {
            row.border_1()
                .border_color(gpui_kit::transparent_black())
                .hover(|s| s.bg(theme::wash()))
        };
        div().child(styled).into_any_element()
    }

    fn render_account_sidebar_row(
        &self,
        idx: usize,
        acc: &PlaceAccountRow,
        single: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let key = (acc.plugin_id.clone(), acc.account_id.clone());
        let selected = self.selection.as_ref().is_some_and(
            |sel| matches!(sel, PlacesSelection::Account(p, a) if p == &key.0 && a == &key.1),
        );
        let plugin_title = crate::i18n::plugin(&acc.plugin_name, &acc.plugin_name_i18n).to_owned();
        let is_expired = acc.account_state == Some(PluginAccountState::Expired);

        let (primary, secondary) = match (&acc.account_name, &acc.account_handle) {
            (Some(name), Some(handle)) if !name.eq_ignore_ascii_case(&plugin_title) => {
                (name.clone(), format!("{plugin_title} · {handle}"))
            }
            (Some(name), None) if !name.eq_ignore_ascii_case(&plugin_title) => {
                (name.clone(), plugin_title.clone())
            }
            (_, Some(handle)) => (plugin_title.clone(), handle.clone()),
            (Some(name), None) => (plugin_title.clone(), name.clone()),
            (None, None) => {
                let sub = if !acc.generic_lists.is_empty() {
                    acc.generic_lists
                        .iter()
                        .map(|l| crate::i18n::plugin(&l.title, &l.title_i18n))
                        .collect::<Vec<_>>()
                        .join(" · ")
                } else {
                    tr!("公开访问", "公開存取", "Public access").to_owned()
                };
                (plugin_title.clone(), sub)
            }
        };

        let acc_clone = acc.clone();
        let row = div()
            .id(SharedString::from(format!(
                "places-acc-{idx}-{}-{}",
                acc.plugin_id,
                acc.account_id.as_deref().unwrap_or("anon")
            )))
            .h(px(46.))
            .px(px(10.))
            .rounded(px(CONTROL_RADIUS))
            .flex()
            .items_center()
            .gap(px(9.))
            .cursor_pointer()
            .key_context(widgets::CONTROL_CONTEXT)
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .on_click(cx.listener(move |this, _, window, cx| {
                if single {
                    this.single_viewing_stage = true;
                }
                this.open_account_row(&acc_clone, window, cx);
            }))
            .child(render_glyph(&plugin_title))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if selected {
                                theme::ink()
                            } else {
                                theme::ink_2()
                            })
                            .child(primary),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(if is_expired {
                                theme::warn()
                            } else {
                                theme::ink_3()
                            })
                            .child(if is_expired {
                                tr_format!(
                                    "{secondary} · 已过期",
                                    "{secondary} · 已過期",
                                    "{secondary} · Expired"
                                )
                            } else {
                                secondary
                            }),
                    ),
            );

        let styled = if selected {
            widgets::lit(row, Toward::Right, theme::accent())
        } else {
            row.border_1()
                .border_color(gpui_kit::transparent_black())
                .hover(|s| s.bg(theme::wash()))
        };
        div().child(styled).into_any_element()
    }

    fn render_recent_sidebar_row(
        &self,
        rec: &RecentPlace,
        single: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let selected = self.selection == Some(PlacesSelection::Recent(rec.id));
        let rec_clone = rec.clone();
        let rec_id = rec.id;
        let day = crate::clock::local(rec.opened_at, "%m-%d").unwrap_or_default();
        let base_sub = rec
            .subtitle
            .clone()
            .unwrap_or_else(|| tr!("粘贴的链接", "貼上的連結", "Pasted link").to_owned());
        let sub = if day.is_empty() {
            base_sub
        } else {
            format!("{base_sub} · {day}")
        };
        let plugin_name = self.plugin_display_name(&rec.plugin_id);

        let row = div()
            .id(SharedString::from(format!("places-recent-{rec_id}")))
            .group("rec-row")
            .h(px(46.))
            .px(px(10.))
            .rounded(px(CONTROL_RADIUS))
            .flex()
            .items_center()
            .gap(px(9.))
            .cursor_pointer()
            .key_context(widgets::CONTROL_CONTEXT)
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .on_click(cx.listener(move |this, _, window, cx| {
                if single {
                    this.single_viewing_stage = true;
                }
                this.open_recent_place(&rec_clone, window, cx);
            }))
            .child(render_glyph(&plugin_name))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if selected {
                                theme::ink()
                            } else {
                                theme::ink_2()
                            })
                            .child(rec.title.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(theme::ink_3())
                            .child(sub),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("places-pin-recent-{rec_id}")))
                    .invisible()
                    .group_hover("rec-row", |s| s.visible())
                    .px(px(7.))
                    .py(px(3.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(theme::outline())
                    .bg(theme::wash())
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .text_size(px(11.))
                    .text_color(theme::ink_2())
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.promote_recent_to_pinned(rec_id, cx);
                    }))
                    .child(tr!("固定", "釘選", "Pin")),
            );

        let styled = if selected {
            widgets::lit(row, Toward::Right, theme::accent())
        } else {
            row.border_1()
                .border_color(gpui_kit::transparent_black())
                .hover(|s| s.bg(theme::wash()))
        };
        div().child(styled).into_any_element()
    }

    /// 渲染右侧位置主舞台（面包屑 + 固定状态 + 整体下载 + 数据视图 + 结算栏）。
    fn render_places_stage(
        &mut self,
        single: bool,
        done_names: &BTreeSet<String>,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(ds_snapshot) = self.stage_dataset.clone() else {
            return div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .p(px(24.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::ink())
                        .child(tr!("选择一个位置开始浏览", "選擇一個位置開始瀏覽", "Select a place to browse")),
                )
                .child(
                    div()
                        .max_w(px(380.))
                        .text_center()
                        .text_size(px(13.))
                        .line_height(px(20.))
                        .text_color(theme::ink_3())
                        .child(tr!(
                            "可在左侧打开已连接的存储与列表账户，或按 ⌘K 粘贴仓库、网盘目录与频道链接。",
                            "可在左側開啟已連接的儲存與清單帳戶，或按 ⌘K 貼上儲存庫、網碟目錄與頻道連結。",
                            "Open a connected account on the left, or press ⌘K to paste a repository, folder, or channel URL."
                        )),
                );
        };

        let breadcrumbs = build_breadcrumbs(&ds_snapshot);
        let existing_pin_id = self.matching_pin_id(&ds_snapshot);
        let can_pin = ds_snapshot.pin_descriptor().is_some();
        let bulk_action = ds_snapshot.bulk_download_action();

        let top_bar = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .when(single, |row| {
                row.child(
                    Button::new(
                        "places-single-back",
                        tr!("‹ 位置", "‹ 位置", "‹ Places"),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.single_viewing_stage = false;
                        cx.notify();
                    })),
                )
            })
            .child(self.render_breadcrumbs_bar(&breadcrumbs, cx))
            .when(can_pin, |row| {
                if let Some(pin_id) = existing_pin_id {
                    row.child(
                        div()
                            .id("places-stage-unpin")
                            .px(px(8.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .hover(|s| s.bg(theme::wash()))
                            .text_size(px(11.5))
                            .text_color(theme::accent())
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.unpin_by_id(pin_id, cx);
                            }))
                            .child(tr!("已固定到常用", "已釘選至常用", "Pinned")),
                    )
                } else {
                    row.child(
                        Button::new(
                            "places-stage-pin",
                            tr!("固定到常用", "釘選至常用", "Pin"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.pin_current_stage(cx);
                        })),
                    )
                }
            })
            .child(div().flex_1())
            .child(
                Button::new(
                    "places-stage-refresh",
                    tr!("刷新", "重新整理", "Refresh"),
                    Kind::Text,
                )
                .size(Size::Small)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.reload_dataset(DatasetHost::PlacesStage, window, cx);
                })),
            )
            .when_some(bulk_action, |row, (label, source)| {
                row.child(
                    Button::new("places-stage-bulk-dl", label, Kind::Secondary)
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_bulk_prepare(source.clone(), window, cx);
                        })),
                )
            });

        let filter_input = self.stage_filter_input.clone();
        let surface = self.render_dataset_surface(
            DatasetHost::PlacesStage,
            single,
            &filter_input,
            done_names,
            cx,
        );
        let dock = self.render_places_settlement_dock(cx);

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .px(px(if single { 16. } else { 24. }))
            .pt(px(16.))
            .pb(px(14.))
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(top_bar)
            .child(surface)
            .children(dock)
    }

    fn render_breadcrumbs_bar(
        &self,
        crumbs: &[(String, Option<BreadcrumbTarget>)],
        cx: &Context<Self>,
    ) -> Div {
        let last_idx = crumbs.len().saturating_sub(1);
        let mut children: Vec<AnyElement> = Vec::new();
        for (idx, (label, target)) in crumbs.iter().enumerate() {
            if idx > 0 {
                children.push(
                    div()
                        .text_size(px(13.))
                        .text_color(theme::alpha(theme::ink(), 0.35))
                        .child("/")
                        .into_any_element(),
                );
            }
            let is_last = idx == last_idx;
            if !is_last && let Some(nav_target) = target.clone() {
                children.push(
                    div()
                        .id(SharedString::from(format!("places-crumb-{idx}")))
                        .max_w(px(180.))
                        .px(px(5.))
                        .py(px(2.))
                        .rounded(px(6.))
                        .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                        .truncate()
                        .text_size(px(13.5))
                        .text_color(theme::ink_3())
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.navigate_breadcrumb(
                                DatasetHost::PlacesStage,
                                nav_target.clone(),
                                window,
                                cx,
                            );
                        }))
                        .child(label.clone())
                        .into_any_element(),
                );
            } else {
                children.push(
                    div()
                        .max_w(px(260.))
                        .truncate()
                        .text_size(px(14.))
                        .font_weight(if is_last {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if is_last {
                            theme::ink()
                        } else {
                            theme::ink_3()
                        })
                        .child(label.clone())
                        .into_any_element(),
                );
            }
        }
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(4.))
            .children(children)
    }

    /// 渲染两阶段整体下载统计与确认浮层（由顶层窗口统一挂载，避免嵌套进 `⌘K` 遮罩产生冒泡误关）。
    pub fn render_bulk_download_modal(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let modal = self.bulk_modal.as_ref()?;

        let panel_body: Div = match modal {
            BulkModalState::Preparing { .. } => div()
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(tr!(
                            "正在统计可下载文件…",
                            "正在統計可下載檔案…",
                            "Counting downloadable files…"
                        )),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .line_height(px(19.))
                        .text_color(theme::ink_2())
                        .child(tr!(
                            "正在按游标遍历子目录与分页条目，确认前不会写入任务列表。",
                            "正在按游標遍歷子目錄與分頁項目，確認前不會寫入任務清單。",
                            "Walking folders and pages by cursor. No tasks are created before confirmation."
                        )),
                )
                .child(
                    div()
                        .pt(px(6.))
                        .flex()
                        .justify_end()
                        .child(
                            Button::new(
                                "bulk-cancel-preparing",
                                tr!("取消", "取消", "Cancel"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dismiss_bulk_modal(window, cx);
                            })),
                        ),
                ),
            BulkModalState::Ready { summary, folder } => {
                let count = summary.file_count;
                let size_str = if summary.total_bytes > 0 {
                    if summary.has_unknown_sizes {
                        tr_format!(
                            "约 {}（部分文件未标明大小）",
                            "約 {}（部分檔案未標明大小）",
                            "~{} (some file sizes unknown)",
                            format::bytes(summary.total_bytes)
                        )
                    } else {
                        tr_format!(
                            "约 {}",
                            "約 {}",
                            "~{}",
                            format::bytes(summary.total_bytes)
                        )
                    }
                } else if summary.has_unknown_sizes {
                    tr!("大小待下载时探测", "大小待下載時探測", "Size determined on start")
                        .to_owned()
                } else {
                    "0 B".to_owned()
                };
                let dest = self.effective_dest_display(folder.as_deref(), cx);
                let plan_id = summary.plan_id.clone();
                let src_title = summary.source_title.clone();

                div()
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .text_size(px(16.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(tr!("确认整体下载", "確認整體下載", "Confirm bulk download")),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .text_color(theme::ink_3())
                                    .child(summary.source_title.clone()),
                            ),
                    )
                    .child(
                        div()
                            .p(px(14.))
                            .rounded(px(CONTROL_RADIUS))
                            .border_1()
                            .border_color(theme::outline())
                            .bg(theme::wash())
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::accent())
                                    .child(tr_format!(
                                        "共 {count} 个文件 · {size_str}",
                                        "共 {count} 個檔案 · {size_str}",
                                        "{count} files · {size_str}"
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme::ink_3())
                                    .child(tr!(
                                        "将按游标分批加入下载队列，并自动保留相对子目录结构。",
                                        "將按游標分批加入下載佇列，並自動保留相對子目錄結構。",
                                        "Enqueued in batches while preserving relative subfolder paths."
                                    )),
                            )
                            .when(summary.truncated_by_limit, |box_el| {
                                box_el.child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(theme::warn())
                                        .child(tr!(
                                            "已达到单次统计上限（5,000 个文件），超出部分可分目录下载。",
                                            "已達到單次統計上限（5,000 個檔案），超出部分可分目錄下載。",
                                            "Reached single-run limit (5,000 files). Download remaining subfolders separately."
                                        )),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .text_size(px(12.5))
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(theme::ink_3())
                                    .child(tr!("保存到", "儲存到", "Save to")),
                            )
                            .child(
                                widgets::mono(
                                    div()
                                        .id("bulk-modal-pick-folder")
                                        .flex_1()
                                        .min_w_0()
                                        .px(px(10.))
                                        .py(px(6.))
                                        .rounded(px(KEY_RADIUS))
                                        .border_1()
                                        .border_color(theme::outline())
                                        .bg(theme::sunken())
                                        .hover(|s| s.border_color(theme::accent()))
                                        .truncate()
                                        .text_color(theme::ink())
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.pick_bulk_modal_folder(window, cx);
                                        })),
                                )
                                .child(dest),
                            ),
                    )
                    .child(
                        div()
                            .pt(px(6.))
                            .flex()
                            .justify_end()
                            .gap(px(10.))
                            .child(
                                Button::new(
                                    "bulk-modal-cancel",
                                    tr!("取消", "取消", "Cancel"),
                                    Kind::Text,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dismiss_bulk_modal(window, cx);
                                })),
                            )
                            .child(
                                Button::new(
                                    "bulk-modal-confirm",
                                    tr_format!(
                                        "加入队列 · {count} 项",
                                        "加入佇列 · {count} 項",
                                        "Add {count} to queue"
                                    ),
                                    Kind::Primary,
                                )
                                .size(Size::Small)
                                .disabled(count == 0)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_bulk_modal(
                                        plan_id.clone(),
                                        src_title.clone(),
                                        count,
                                        window,
                                        cx,
                                    );
                                })),
                            ),
                    )
            }
            BulkModalState::Confirming {
                source_title,
                file_count,
                ..
            } => div()
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(tr_format!(
                            "正在分批加入队列（共 {file_count} 项）…",
                            "正在分批加入佇列（共 {file_count} 項）…",
                            "Adding {file_count} files in batches…"
                        )),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(12.5))
                        .text_color(theme::ink_3())
                        .child(source_title.clone()),
                )
                .child(
                    div()
                        .pt(px(6.))
                        .flex()
                        .justify_end()
                        .child(
                            Button::new(
                                "bulk-cancel-confirming",
                                tr!("停止后续批次", "停止後續批次", "Stop remaining batches"),
                                Kind::Warn,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dismiss_bulk_modal(window, cx);
                            })),
                        ),
                ),
            BulkModalState::Failed { message } => div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::warn())
                        .child(tr!("整体下载未能开始", "整體下載未能開始", "Could not start bulk download")),
                )
                .child(widgets::error_text(message.clone()))
                .child(
                    div()
                        .pt(px(4.))
                        .flex()
                        .justify_end()
                        .child(
                            Button::new(
                                "bulk-close-failed",
                                tr!("关闭", "關閉", "Close"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dismiss_bulk_modal(window, cx);
                            })),
                        ),
                ),
        };

        Some(
            div()
                .id("places-bulk-scrim")
                .occlude()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .bg(theme::alpha(gpui_kit::black(), 0.56))
                .flex()
                .items_center()
                .justify_center()
                .p(px(20.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id("places-bulk-panel")
                        .track_focus(&self.bulk_modal_focus)
                        .w(px(460.))
                        .max_w_full()
                        .p(px(22.))
                        .rounded(px(CONTAINER_RADIUS))
                        .border_1()
                        .border_color(theme::outline())
                        .bg(theme::bg())
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(panel_body),
                )
                .into_any_element(),
        )
    }
}

fn build_breadcrumbs(ds: &DatasetState) -> Vec<(String, Option<BreadcrumbTarget>)> {
    let mut out: Vec<(String, Option<BreadcrumbTarget>)> = Vec::new();
    match &ds.body {
        DatasetBody::StorageRoots { .. } => {
            let root_title = ds
                .account_label
                .clone()
                .unwrap_or_else(|| ds.plugin_name.clone());
            out.push((root_title, None));
        }
        DatasetBody::StorageFolder {
            root,
            root_name,
            root_kind,
            has_multiple_roots,
            path,
            ..
        } => {
            if *has_multiple_roots {
                let acct_title = ds
                    .account_label
                    .clone()
                    .unwrap_or_else(|| ds.plugin_name.clone());
                out.push((acct_title, Some(BreadcrumbTarget::AccountRoots)));
            }
            let segments: Vec<&str> = path
                .trim_matches('/')
                .split('/')
                .filter(|s| !s.is_empty())
                .collect();
            if segments.is_empty() {
                out.push((root_name.clone(), None));
            } else {
                out.push((
                    root_name.clone(),
                    Some(BreadcrumbTarget::StoragePath {
                        root: root.clone(),
                        root_name: root_name.clone(),
                        root_kind: *root_kind,
                        path: String::new(),
                    }),
                ));
                let mut acc_path = String::new();
                for (i, seg) in segments.iter().enumerate() {
                    if !acc_path.is_empty() {
                        acc_path.push('/');
                    }
                    acc_path.push_str(seg);
                    let target = (i + 1 < segments.len()).then(|| BreadcrumbTarget::StoragePath {
                        root: root.clone(),
                        root_name: root_name.clone(),
                        root_kind: *root_kind,
                        path: format!("/{acc_path}"),
                    });
                    out.push(((*seg).to_owned(), target));
                }
            }
        }
        DatasetBody::Generic { history, page, .. } => {
            if !page.path.is_empty() {
                if !page.path[0].label.eq_ignore_ascii_case(&ds.plugin_name) {
                    out.push((ds.plugin_name.clone(), None));
                }
                let last = page.path.len().saturating_sub(1);
                for (idx, crumb) in page.path.iter().enumerate() {
                    let target = (idx < last).then(|| BreadcrumbTarget::GenericTarget {
                        target: crumb.target.clone(),
                        history_len: 0,
                    });
                    out.push((crumb.label.clone(), target));
                }
            } else {
                for (idx, (lbl, tgt)) in history.iter().enumerate() {
                    out.push((
                        lbl.clone(),
                        Some(BreadcrumbTarget::GenericTarget {
                            target: tgt.clone(),
                            history_len: idx,
                        }),
                    ));
                }
                out.push((page.title.clone(), None));
            }
        }
        DatasetBody::Loading { title } | DatasetBody::Error { title, .. } => {
            out.push((title.clone(), None));
        }
        DatasetBody::DownloadBatch { title, .. } => {
            out.push((title.clone(), None));
        }
    }
    out
}
