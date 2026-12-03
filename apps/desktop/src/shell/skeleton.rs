//! 舞台的骨架：标题块在左上；圆盘与盘内读数；下半部自下而上是操作一行（左边是最近的信号）、分隔线、内容区（读数、
//! 说明、几组选项、流的列表、BT 的诊断）、步骤条。选清晰度时各档列在圆盘右边、HLS 另有各档的环；选文件时圆盘让到
//! 左上，文件列表在它右边。改请求头的面板盖在下半部上。各状态填什么见 [`crate::stage`]；这里排版、把点击接到任务
//! 上。舞台的各块按窗口坐标绝对定位（[`Layout`]），圆心报给窗口背景，日冕从它边上放出。

use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Pixels, Point, StatefulInteractiveElement as _, Styled as _, Task, canvas, div, point, px,
    uniform_list,
};
use hs_dlx_app::{Check, Status, TaskId};
use hs_dlx_scene::Mode;

use super::Shell;
use crate::backdrop;
use crate::stage::{
    self, Choosing, DiscAt, FileItem, FileLine, Group, GroupBody, Item, Options, Pick, Scene,
    Trouble,
};
use crate::tasks::{Row, resume_label};
use crate::ui::TITLE_HEIGHT;
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size, Toward, ring};
use crate::{disk_access, format, theme};

/// 列表一栏右边到舞台的内容的间距、舞台的内容离窗口右边多远。
pub(super) const STAGE_GAP: f32 = 44.;
pub(super) const STAGE_RIGHT: f32 = 24.;
/// 舞台的最小宽：一行放得下四格读数与操作。
pub(super) const STAGE_MIN_WIDTH: f32 = 560.;
/// 有舞台时窗口的最小高：圆盘（半径最小时）与下半部不重叠。
pub(super) const STAGE_MIN_HEIGHT: f32 = 700.;
/// 标题块离顶栏多远、最宽多少。
const TITLE_TOP: f32 = 20.;
const TITLE_WIDTH: f32 = 360.;
/// 下半部离窗口底边多远、最高到圆盘下方多远：内容多时内容区在这之间滚动，不压到圆盘上。
const BOTTOM: f32 = 24.;
const BELOW_DISC: f32 = 24.;
/// 以 900 点高的窗口为准（稿）：圆心离窗口顶 372。圆盘半径为窗口高的六分之一，限在这两者之间。
const CENTER_SHARE: f32 = 372. / 900.;
const MIN_RADIUS: f32 = 110.;
const MAX_RADIUS: f32 = 168.;
/// 圆心在舞台的内容（列表一栏右边 [`STAGE_GAP`] 到窗口右边 [`STAGE_RIGHT`]）宽的中点偏左多少：1440 × 900 的窗口
/// 里圆心在 (1030, 372)（稿）。
const CENTER_LEFT: f32 = 6.;
/// 圆盘让到左上时（选文件，稿 C6）：半径对舞台圆盘半径之比、离舞台左边与离窗口顶（按窗口高的比）多远。
const ASIDE_SCALE: f32 = 0.8;
const ASIDE_LEFT: f32 = 24.;
const ASIDE_TOP_SHARE: f32 = 300. / 900.;
/// 圆盘让到左上时：右边的文件列表离圆盘多远、离顶栏多远；下半部固定占窗口底部这么高（步骤条、两组选项、操作一行），
/// 文件列表到它上方。
const ASIDE_LIST_GAP: f32 = 48.;
const ASIDE_LIST_TOP: f32 = 72.;
const ASIDE_BELOW: f32 = 200.;
/// 各档的一列：宽、离圆盘（HLS 为最外一环）多远、一档的高。
const TIER_WIDTH: f32 = 210.;
const TIER_GAP: f32 = 24.;
const TIER_HEIGHT: f32 = 54.;
/// 文件列表一行的高。
const FILE_HEIGHT: f32 = 40.;

/// 云离线的文件一行的高、最多露出几行。
const CLOUD_FILE_HEIGHT: f32 = 26.;
const CLOUD_FILES_SHOWN: usize = 4;
/// 录制直播时的细环离圆盘边多远；断开的一处画多长（整圈为 1）。
const GAP_RING: f32 = 8.;
const GAP_SPAN: f32 = 0.008;

/// 舞台的位置（窗口坐标，逻辑点）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Layout {
    /// 舞台的内容的左边
    pub left: f32,
    pub center: (f32, f32),
    pub radius: f32,
    /// 窗口的宽与高
    pub width: f32,
    pub height: f32,
}

/// 窗口宽 `width`、高 `height`，列表一栏宽 `column`（左边距 `column_left`）时舞台的位置。
pub(super) fn layout(width: f32, height: f32, column_left: f32, column: f32) -> Layout {
    let left = column_left + column + STAGE_GAP;
    let right = width - STAGE_RIGHT;
    Layout {
        left,
        center: ((left + right) / 2. - CENTER_LEFT, height * CENTER_SHARE),
        radius: (height / 6.).clamp(MIN_RADIUS, MAX_RADIUS),
        width,
        height,
    }
}

/// 一个 BT 任务的诊断：在诊断中，或诊断的结果（诊断不了时为原因）。只对诊断时那一次运行（任务停过、开始或停止了做种
/// 之后不再显示）。
pub(super) struct Diagnosis {
    id: TaskId,
    /// 诊断时任务的运行：停下的次数（[`Row::reading`]）与在不在做种
    run: (u64, bool),
    result: Option<Result<Vec<Check>, String>>,
    _running: Task<()>,
}

impl Shell {
    /// 任务 `row` 的舞台：`scene` 为它此刻要填的，放在 `layout`。返回的一层撑满窗口（原点即窗口的原点）。
    pub(super) fn render_stage(
        &self,
        row: &Row,
        scene: Scene,
        layout: Layout,
        cx: &Context<Self>,
    ) -> Div {
        let Scene {
            readout,
            mode,
            disc: at,
            steps,
            trouble,
            stats,
            notes,
            files,
            diagnose,
            gaps,
            choosing,
            acts,
        } = scene;
        let id = row.task.id;
        // 各档列在圆盘（HLS 为最外一环）右边：舞台右边放不下时圆盘往左挪，至多挪到最外一环贴着舞台的左边
        let layout = match &choosing {
            Some(Choosing {
                options: Options::Tiers { rings, .. },
                ..
            }) => {
                let extent = rings.iter().map(|(_, ratio)| *ratio).fold(1., f32::max);
                let reach = layout.radius * extent;
                let fits = layout.width - STAGE_RIGHT - TIER_WIDTH - TIER_GAP - reach;
                let x = layout.center.0.min(fits).max(layout.left + reach);
                Layout {
                    center: (x, layout.center.1),
                    ..layout
                }
            }
            _ => layout,
        };
        let (center, radius) = match at {
            DiscAt::Stage { scale } => (layout.center, layout.radius * scale),
            DiscAt::Aside => {
                let radius = layout.radius * ASIDE_SCALE;
                (
                    (
                        layout.left + ASIDE_LEFT + radius,
                        layout.height * ASIDE_TOP_SHARE,
                    ),
                    radius,
                )
            }
        };
        let disc = stage::disc(
            point(px(center.0), px(center.1)),
            radius,
            mode,
            stage::readout(&readout, radius),
            cx,
        );
        // 下半部最高到哪：圆盘（HLS 为最外一环）下方，圆盘让到左上时为窗口底部固定的一块
        let mut reach = radius;
        let mut content: Vec<AnyElement> = Vec::new();
        let mut placed: Vec<AnyElement> = Vec::new();
        if let Some(Choosing { options, groups }) = choosing {
            match options {
                Options::None => {}
                Options::Tiers { items, rings } => {
                    let extent = rings.iter().map(|(_, ratio)| *ratio).fold(1., f32::max);
                    reach = reach.max(layout.radius * extent);
                    let selected = items.iter().find(|item| item.selected).map(|item| item.at);
                    placed.extend(rings_around(&rings, selected, layout, cx));
                    let left = layout.center.0 + layout.radius * extent + TIER_GAP;
                    if left + TIER_WIDTH <= layout.width - STAGE_RIGHT {
                        let height = items.len() as f32 * (TIER_HEIGHT + 4.);
                        let top =
                            (layout.center.1 - height / 2.).max(TITLE_HEIGHT + ASIDE_LIST_TOP);
                        let bottom = layout.center.1 + layout.radius * extent;
                        placed.push(
                            div()
                                .id("tiers")
                                .absolute()
                                .left(px(left))
                                .top(px(top))
                                .w(px(TIER_WIDTH))
                                .max_h(px((bottom - top).max(TIER_HEIGHT)))
                                .overflow_y_scroll()
                                .child(self.options_list(id, items, cx))
                                .into_any_element(),
                        );
                    } else {
                        // 圆盘右边放不下：列进内容区
                        content.push(self.options_list(id, items, cx).into_any_element());
                    }
                }
                Options::Files(items) => {
                    placed.push(
                        self.file_list(id, items, center.0 + radius + ASIDE_LIST_GAP, cx)
                            .into_any_element(),
                    );
                }
                Options::Streams(items) => {
                    content.push(self.options_list(id, items, cx).into_any_element());
                }
            }
            if !groups.is_empty() {
                content.push(self.groups_row(id, groups, cx).into_any_element());
            }
        }
        if let Some(trouble) = trouble {
            content.push(self.trouble_section(trouble, cx).into_any_element());
        }
        if !stats.is_empty() {
            let columns = stats.len();
            content.push(widgets::stats(stats, columns).into_any_element());
        }
        if !notes.is_empty() {
            content.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .children(
                        notes
                            .into_iter()
                            .map(|note| widgets::note(note.text, note.warn)),
                    )
                    .into_any_element(),
            );
        }
        if !files.is_empty() {
            content.push(cloud_files(files).into_any_element());
        }
        if diagnose && let Some(section) = self.diagnosis_section(row, cx) {
            content.push(section.into_any_element());
        }
        if let Some(gaps) = gaps {
            placed.push(gap_ring(gaps, center, radius, cx));
        }
        // 正在走的一步与日冕同色
        let now = match mode {
            Mode::Recording { .. } => theme::live(),
            Mode::Seeding { .. } => theme::deep(),
            _ => theme::accent(),
        };
        let below_top = match at {
            DiscAt::Aside => layout.height - BOTTOM - ASIDE_BELOW,
            DiscAt::Stage { .. } => center.1 + reach + BELOW_DISC,
        };
        let below = div()
            .absolute()
            .left(px(layout.left))
            .right(px(STAGE_RIGHT))
            .top(px(below_top))
            .bottom(px(BOTTOM))
            .flex()
            .flex_col()
            .justify_end()
            .gap(px(20.))
            .child(widgets::steps(steps, now).flex_none())
            .when(!content.is_empty(), |below| {
                below.child(
                    div()
                        .id("stage-content")
                        .min_h_0()
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(16.))
                        .children(content),
                )
            })
            .child(div().flex_none().h(px(1.)).bg(theme::rule()))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_end()
                    .gap(px(24.))
                    .child(stage::record(row).flex_1().min_w_0())
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(10.))
                            .children(acts.into_iter().map(|act| self.act(row, act, cx))),
                    ),
            );
        let headers = self
            .editing_headers
            .as_ref()
            .filter(|(editing, _)| *editing == id)
            .map(|(_, editor)| {
                div()
                    .id("headers-panel")
                    .occlude()
                    .absolute()
                    .left(px(layout.left))
                    .right(px(STAGE_RIGHT))
                    .top(px(below_top))
                    .bottom(px(BOTTOM))
                    .p(px(20.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .rounded(px(widgets::CONTAINER_RADIUS))
                    .bg(theme::bg())
                    .border_1()
                    .border_color(theme::outline())
                    .child(widgets::caption("请求头"))
                    .child(
                        div()
                            .id("headers-editor")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .child(editor.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(10.))
                            .child(Button::new("headers-cancel", "取消", Kind::Text).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.editing_headers = None;
                                    cx.notify();
                                }),
                            ))
                            .child(
                                Button::new("headers-save", save_label(row), Kind::Primary)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_stage_headers(window, cx)
                                    })),
                            ),
                    )
            });
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .child(title(row, layout.left))
            .children(placed)
            .child(disc)
            // 点别处收起「更多」
            .when(self.more == Some(id), |stage| {
                stage.child(
                    div()
                        .id("close-more")
                        .absolute()
                        .size_full()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.more = None;
                            cx.notify();
                        })),
                )
            })
            // 改请求头的面板盖在下半部的位置上，开着时不画下半部
            .map(|stage| match headers {
                Some(panel) => stage.child(panel),
                None => stage.child(below),
            })
    }

    /// 一列可选的（各档、各条流）：选中的照「选中」的画法，朝圆盘的左边亮；不能用的写原因、点不了。
    fn options_list(&self, id: TaskId, items: Vec<Item>, cx: &Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .children(items.into_iter().map(|item| {
                let at = item.at;
                let row = div()
                    .id(("option", at))
                    .flex()
                    .items_center()
                    .gap(px(16.))
                    .px(px(14.))
                    .py(px(8.))
                    .rounded(px(CONTROL_RADIUS))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate()
                                    .text_color(if item.usable {
                                        theme::ink()
                                    } else {
                                        theme::ink_3()
                                    })
                                    .child(item.title),
                            )
                            .child(
                                div()
                                    .mt(px(2.))
                                    .text_size(px(12.))
                                    .truncate()
                                    .text_color(if item.usable {
                                        theme::ink_2()
                                    } else {
                                        theme::warn()
                                    })
                                    .child(item.detail),
                            ),
                    )
                    .children(item.tag.map(|tag| {
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(theme::ink_2())
                            .child(tag)
                    }));
                let row = if item.selected && item.usable {
                    widgets::lit(row, Toward::Left, theme::accent())
                } else {
                    row.border_1().border_color(gpui_kit::transparent_black())
                };
                if item.usable {
                    row.cursor_pointer()
                        .hover(|style| style.bg(theme::wash()))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.pick(id, Pick::Tier(at), cx)),
                        )
                } else {
                    row
                }
            }))
    }

    /// 内容区里的几组选项，横排：小标题与可选的几项，或保存目录与「更改」。
    fn groups_row(&self, id: TaskId, groups: Vec<Group>, cx: &Context<Self>) -> Div {
        div()
            .flex()
            .flex_wrap()
            .gap_x(px(32.))
            .gap_y(px(16.))
            .children(groups.into_iter().enumerate().map(|(index, group)| {
                let body: AnyElement = match group.body {
                    GroupBody::Chips(chips) => div()
                        .flex()
                        .flex_wrap()
                        .gap(px(8.))
                        .children(chips.into_iter().enumerate().map(|(at, chip)| {
                            let pick = chip.pick;
                            widgets::chip(
                                ("chip", index * 100 + at),
                                chip.label,
                                chip.selected,
                                Toward::Left,
                                cx.listener(move |this, _, _, cx| this.pick(id, pick.clone(), cx)),
                            )
                        }))
                        .into_any_element(),
                    GroupBody::Folder(path) => div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(widgets::field(path).w(px(220.)))
                        .child(
                            Button::new("folder", "更改", Kind::Secondary)
                                .size(Size::Small)
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.pick_folder(id, cx)),
                                ),
                        )
                        .into_any_element(),
                };
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(widgets::caption(group.caption))
                    .child(body)
            }))
    }

    /// 种子里的文件，在让到左上的圆盘右边（左边从 `left` 起）：上面是全选、全不选，下面按行列出（上千个文件时只画看得
    /// 见的行），点一行勾上或去掉。
    fn file_list(&self, id: TaskId, items: Vec<FileItem>, left: f32, cx: &Context<Self>) -> Div {
        let items = Rc::new(items);
        let shell = cx.entity().downgrade();
        let count = items.len();
        let rows = uniform_list("files", count, move |range, _, _| {
            range
                .map(|index| {
                    let item = &items[index];
                    let at = item.at;
                    let shell = shell.clone();
                    div()
                        .id(("file", at))
                        .w_full()
                        .h(px(FILE_HEIGHT))
                        .px(px(12.))
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .rounded(px(CONTROL_RADIUS))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::wash()))
                        .on_click(move |_, _, cx| {
                            // 窗口关了时不再需要
                            let _closed =
                                shell.update(cx, |this, cx| this.pick(id, Pick::File(at), cx));
                        })
                        .child(check(item.wanted))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13.))
                                .text_color(if item.wanted {
                                    theme::ink()
                                } else {
                                    theme::ink_3()
                                })
                                .child(item.path.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .child(item.size.clone()),
                        )
                })
                .collect()
        })
        .flex_1();
        div()
            .absolute()
            .left(px(left))
            .right(px(STAGE_RIGHT))
            .top(px(TITLE_HEIGHT + ASIDE_LIST_TOP))
            .bottom(px(BOTTOM + ASIDE_BELOW + 16.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .px(px(12.))
                    .child(widgets::caption("文件").flex_1())
                    .child(
                        Button::new("all-files", "全选", Kind::Text)
                            .size(Size::Small)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.pick(id, Pick::AllFiles(true), cx)
                            })),
                    )
                    .child(
                        Button::new("no-files", "全不选", Kind::Text)
                            .size(Size::Small)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.pick(id, Pick::AllFiles(false), cx)
                            })),
                    ),
            )
            .child(rows)
    }

    /// 失败的原因与怎么办；没有权限读浏览器的数据时另给打开系统设置的按钮。
    fn trouble_section(&self, trouble: Trouble, cx: &Context<Self>) -> Div {
        let denied = trouble.cookies && self.tasks.read(cx).cookies_denied().is_some();
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .text_size(px(17.))
                    .line_height(px(24.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(trouble.reason),
            )
            .child(
                div()
                    .text_size(px(13.))
                    .line_height(px(20.))
                    .text_color(theme::ink_2())
                    .child(trouble.advice),
            )
            .children(denied.then(disk_access::button).flatten())
    }

    /// 在下或做种的 BT 任务的诊断一节：没诊断过时是「诊断」按钮，诊断中写在诊断，诊断过的逐项列出结论（可再诊断）。
    pub(super) fn diagnosis_section(&self, row: &Row, cx: &Context<Self>) -> Option<Div> {
        let active = row.task.status == Status::Running || row.task.seeding;
        if row.task.spec.torrent().is_none() || !active {
            return None;
        }
        let id = row.task.id;
        let run = (row.reading, row.task.seeding);
        let shown = self
            .diagnosis
            .as_ref()
            .filter(|diagnosis| diagnosis.id == id && diagnosis.run == run);
        let button = |label: &'static str| {
            Button::new("diagnose", label, Kind::Secondary)
                .size(Size::Small)
                .on_click(cx.listener(move |this, _, _, cx| this.diagnose(id, run, cx)))
        };
        let body: AnyElement =
            match shown.map(|diagnosis| &diagnosis.result) {
                None => button("诊断网络与节点").into_any_element(),
                Some(None) => widgets::note("在诊断…", false).into_any_element(),
                Some(Some(Err(reason))) => div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(8.))
                    .child(widgets::error_text(reason.clone()))
                    .child(button("再诊断一次"))
                    .into_any_element(),
                Some(Some(Ok(checks))) => div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(8.))
                    .children(checks.iter().map(|check| {
                        widgets::check_line(check.level, &check.text).into_any_element()
                    }))
                    .child(button("再诊断一次"))
                    .into_any_element(),
            };
        Some(
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(8.))
                .child(widgets::caption("诊断"))
                .child(body),
        )
    }

    /// 诊断 BT 任务 `id`（这时的运行为 `run`），结果写进诊断一节；之前的结果作废。
    fn diagnose(&mut self, id: TaskId, run: (u64, bool), cx: &mut Context<Self>) {
        let handle = self.tasks.read(cx).service().diagnose(id);
        let running = cx.spawn(async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(checks)) => Ok(checks),
                Ok(Err(error)) => Err(error.to_string()),
                Err(join) => Err(format!("诊断中途出错：{join}")),
            };
            // 诊断期间窗口关掉时不再需要结果
            let _closed = this.update(cx, |this, cx| {
                if let Some(diagnosis) = this.diagnosis.as_mut().filter(|d| d.id == id) {
                    diagnosis.result = Some(result);
                    cx.notify();
                }
            });
        });
        self.diagnosis = Some(Diagnosis {
            id,
            run,
            result: None,
            _running: running,
        });
        cx.notify();
    }
}

/// 云离线的文件，一行一个；多时只露出 [`CLOUD_FILES_SHOWN`] 行、在里面滚动。
fn cloud_files(files: Vec<FileLine>) -> impl IntoElement {
    let files = Rc::new(files);
    let count = files.len();
    let height = count.min(CLOUD_FILES_SHOWN) as f32 * CLOUD_FILE_HEIGHT;
    uniform_list("cloud-files", count, move |range, _, _| {
        range
            .map(|index| {
                let file = &files[index];
                let (name, state) = if file.skipped {
                    (theme::ink_3(), theme::warn())
                } else if file.active {
                    (theme::ink(), theme::accent())
                } else {
                    (theme::ink(), theme::ink_2())
                };
                div()
                    .w_full()
                    .h(px(CLOUD_FILE_HEIGHT))
                    .flex()
                    .items_center()
                    .gap(px(16.))
                    .text_size(px(12.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .text_color(name)
                            .child(file.name.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(theme::ink_2())
                            .child(file.size.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(110.))
                            .text_color(state)
                            .child(file.state.clone()),
                    )
            })
            .collect()
    })
    .h(px(height))
    .flex_none()
}

/// 录制直播时圆盘外缘的细环：一圈一小时，断开的各处 `gaps`（0 到 1）是警告色的短弧；圆心跟着背景里日冕此刻的位置。
fn gap_ring(gaps: Vec<f32>, center: (f32, f32), radius: f32, cx: &Context<Shell>) -> AnyElement {
    let center =
        backdrop::shown_disc(cx).map_or(point(px(center.0), px(center.1)), |(shown, _)| shown);
    let radius = px(radius + GAP_RING);
    canvas(
        |_, _, _| {},
        move |bounds, (), window, _| {
            ring::arc(bounds, 1., 0., 1., theme::alpha(theme::ink(), 0.18), window);
            for gap in &gaps {
                ring::arc(
                    bounds,
                    4.,
                    gap - GAP_SPAN / 2.,
                    GAP_SPAN,
                    theme::warn(),
                    window,
                );
            }
        },
    )
    .absolute()
    .left(center.x - radius)
    .top(center.y - radius)
    .size(radius * 2.)
    .into_any_element()
}

/// 改请求头的面板上保存按钮写什么：还没定下的从头准备；停着的看改了请求头要不要接着跑。
fn save_label(row: &Row) -> String {
    if !super::operations::resumes_after_headers(row) {
        "保存".to_owned()
    } else if row.task.spec.pending().is_some() {
        "保存并重新检测".to_owned()
    } else {
        let failed = matches!(row.task.status, Status::Failed(_));
        format!("保存并{}", resume_label(failed, row.task.write_only))
    }
}

/// 勾选框：勾上时为主色底。
fn check(on: bool) -> Div {
    let frame = div()
        .flex_none()
        .size(px(16.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(5.))
        .border_1()
        .text_size(px(11.));
    if on {
        frame
            .bg(theme::accent())
            .border_color(theme::accent())
            .text_color(theme::on())
            .child("✓")
    } else {
        frame.border_color(theme::alpha(theme::ink(), 0.4))
    }
}

/// HLS 各档的环（`rings`：档的下标与半径对舞台圆盘半径之比），选中的那一档 `selected` 即圆盘、不另画；圆心跟着背景里
/// 日冕此刻的位置。
fn rings_around(
    rings: &[(usize, f32)],
    selected: Option<usize>,
    layout: Layout,
    cx: &Context<Shell>,
) -> Vec<AnyElement> {
    let center: Point<Pixels> = backdrop::shown_disc(cx).map_or(
        point(px(layout.center.0), px(layout.center.1)),
        |(shown, _)| shown,
    );
    rings
        .iter()
        .filter(|(index, _)| Some(*index) != selected)
        .map(|(_, ratio)| {
            let radius = px(layout.radius * ratio);
            div()
                .absolute()
                .left(center.x - radius)
                .top(center.y - radius)
                .size(radius * 2.)
                .rounded_full()
                .border_1()
                .border_color(theme::alpha(theme::ink(), 0.18))
                .into_any_element()
        })
        .collect()
}

/// 标题块：任务名（20 号，最多两行）与下面一行来源与种类。
fn title(row: &Row, left: f32) -> Div {
    let spec = &row.task.spec;
    let kind = match &spec.kind {
        hs_dlx_app::Kind::Pending(_) => None,
        hs_dlx_app::Kind::Hls(_) => Some("HLS"),
        hs_dlx_app::Kind::File(_) => Some("文件"),
        hs_dlx_app::Kind::Torrent(_) => Some("BT"),
        hs_dlx_app::Kind::Cloud(_) => Some("PikPak 云离线"),
        hs_dlx_app::Kind::Web(_) => Some("网页视频"),
    };
    let source = format::source(&spec.url);
    div()
        .absolute()
        .left(px(left))
        .top(px(TITLE_HEIGHT + TITLE_TOP))
        .w(px(TITLE_WIDTH))
        .child(
            div()
                .text_size(px(20.))
                .line_height(px(26.))
                .font_weight(FontWeight::SEMIBOLD)
                .line_clamp(2)
                .child(spec.title.clone()),
        )
        .child(
            div()
                .mt(px(4.))
                .text_size(px(12.))
                .text_color(theme::ink_2())
                .truncate()
                .child(match kind {
                    Some(kind) => format!("{source} · {kind}"),
                    None => source,
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1440 × 900、列表一栏 592 宽时与稿一致：舞台从 656 起，圆心 (1030, 372)，半径 150。
    #[test]
    fn the_stage_matches_the_mockup() {
        let layout = layout(1440., 900., 20., 592.);
        assert_eq!(layout.left, 656.);
        assert_eq!(layout.center, (1030., 372.));
        assert_eq!(layout.radius, 150.);
        assert_eq!(super::layout(1440., 500., 20., 592.).radius, MIN_RADIUS);
    }
}
