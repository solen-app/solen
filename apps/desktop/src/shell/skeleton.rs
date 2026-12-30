//! 舞台的骨架：标题块在左上；圆盘与盘内读数；下半部自下而上是操作一行（左边是最近的信号）、分隔线、内容区（读数、
//! 说明、几组选项、流的列表、BT 的诊断）、步骤条。选清晰度时各档列在圆盘右边、HLS 另有各档的环；选文件时圆盘让到
//! 左上，文件列表在它右边。改请求头的面板盖在下半部上。单栏（[`super::single_column`]）时舞台占满窗口：标题块上面是
//! 返回列表的按钮，圆盘居中，读数两格一行，信号在内容区的最后；选文件时没有圆盘，文件列表占它的位置。各状态填什么
//! 见 [`crate::stage`]；这里排版、把点击接到任务上。舞台的各块按窗口坐标绝对定位（[`Layout`]），圆心报给窗口背景，
//! 日冕从它边上放出。

use std::rc::Rc;

use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Pixels, Point, StatefulInteractiveElement as _, Styled as _, Task, UniformListScrollHandle,
    canvas, div, point, px, uniform_list,
};
use solen_app::{Check, ChecksumMatch, Status, TaskId};
use solen_scene::Mode;

use super::Shell;
use crate::backdrop;
use crate::stage::{
    self, Choosing, DiscAt, FileItem, FileLine, Group, GroupBody, Item, Options, Pick, Scene,
    Trouble,
};
use crate::tasks::{Row, resume_label};
use crate::ui::TITLE_HEIGHT;
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size, Toward, ring};
use crate::{format, theme};

/// 列表一栏右边到舞台的内容的间距、舞台的内容离窗口右边多远；单栏时离窗口左右两边多远。
const STAGE_GAP: f32 = 44.;
const STAGE_RIGHT: f32 = 24.;
const SINGLE_SIDE: f32 = 20.;
/// 双栏时舞台的内容的最小宽：一行放得下四格读数与操作。
const STAGE_MIN_WIDTH: f32 = 576.;
/// 双栏时舞台连同两边的间距的最小宽。
pub(super) const STAGE_ROOM: f32 = STAGE_GAP + STAGE_MIN_WIDTH + STAGE_RIGHT;
/// 标题块离顶栏多远、最宽多少。
const TITLE_TOP: f32 = 20.;
const TITLE_WIDTH: f32 = 360.;
/// 单栏时：返回按钮与标题块离窗口顶多远、标题块（名字一行）到哪为止。
pub(super) const BACK_TOP: f32 = 64.;
const SINGLE_TITLE_TOP: f32 = 106.;
pub(super) const SINGLE_TITLE_BOTTOM: f32 = 160.;
/// 下半部离窗口底边多远、最高到圆盘下方多远：内容多时内容区在这之间滚动，不压到圆盘上。
pub(super) const BOTTOM: f32 = 24.;
const BELOW_DISC: f32 = 24.;
/// 以 900 点高的窗口为准（稿）：圆心离窗口顶 372。圆盘半径为窗口高的六分之一，限在这两者之间。
const CENTER_SHARE: f32 = 372. / 900.;
const MIN_RADIUS: f32 = 110.;
const MAX_RADIUS: f32 = 168.;
/// 圆心在舞台的内容（列表一栏右边 [`STAGE_GAP`] 到窗口右边 [`STAGE_RIGHT`]）宽的中点偏左多少：1440 × 900 的窗口
/// 里圆心在 (1030, 372)（稿）。
const CENTER_LEFT: f32 = 6.;
/// 单栏时：圆心离窗口顶（按窗口高的比），圆盘半径对窗口宽之比（稿 C11：720 宽时圆心 (360, 330)、半径 150）。
const SINGLE_CENTER_SHARE: f32 = 330. / 900.;
const SINGLE_RADIUS_SHARE: f32 = 150. / 720.;
/// 圆盘让到左上时（选文件，稿 C6）：半径对舞台圆盘半径之比、离舞台左边与离窗口顶（按窗口高的比）多远。
const ASIDE_SCALE: f32 = 0.8;
const ASIDE_LEFT: f32 = 24.;
const ASIDE_TOP_SHARE: f32 = 300. / 900.;
/// 圆盘让到左上时：右边的文件列表离圆盘多远、离顶栏多远；下半部固定占窗口底部这么高（步骤条、两组选项、操作一行），
/// 文件列表到它上方。
const ASIDE_LIST_GAP: f32 = 48.;
const ASIDE_LIST_TOP: f32 = 72.;
const ASIDE_BELOW: f32 = 302.;
/// 各档的一列：最小宽、最大宽、离圆盘（HLS 为最外一环）多远、一档的高。
const TIER_MIN_WIDTH: f32 = 216.;
const TIER_MAX_WIDTH: f32 = 296.;
const TIER_GAP: f32 = 24.;
const TIER_HEIGHT: f32 = 60.;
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
    /// 舞台的内容的左边与右边
    pub left: f32,
    pub right: f32,
    pub center: (f32, f32),
    pub radius: f32,
    /// 窗口的宽与高
    pub width: f32,
    pub height: f32,
    /// 单栏：舞台占满窗口
    pub single: bool,
}

impl Layout {
    /// 窗口宽 `width`、高 `height`，列表一栏的右边到 `column` 时舞台的位置。
    pub(super) fn beside(column: f32, width: f32, height: f32) -> Layout {
        let left = column + STAGE_GAP;
        let right = width - STAGE_RIGHT;
        Layout {
            left,
            right,
            center: ((left + right) / 2. - CENTER_LEFT, height * CENTER_SHARE),
            radius: (height / 6.).clamp(MIN_RADIUS, MAX_RADIUS),
            width,
            height,
            single: false,
        }
    }

    /// 单栏、窗口宽 `width`、高 `height` 时舞台的位置；窗口矮时圆盘往下让到标题块下面。
    pub(super) fn single(width: f32, height: f32) -> Layout {
        let radius = (width * SINGLE_RADIUS_SHARE)
            .min(height / 6.)
            .clamp(MIN_RADIUS, MAX_RADIUS);
        Layout {
            left: SINGLE_SIDE,
            right: width - SINGLE_SIDE,
            center: (
                width / 2.,
                (height * SINGLE_CENTER_SHARE).max(SINGLE_TITLE_BOTTOM + radius),
            ),
            radius,
            width,
            height,
            single: true,
        }
    }

    /// 舞台的内容离窗口右边多远。
    pub(super) fn margin(&self) -> f32 {
        self.width - self.right
    }

    /// 文件列表的左边与顶：双栏时在让到左上的圆盘右边，单栏时在标题块下面。
    fn files(&self) -> (f32, f32) {
        if self.single {
            (self.left, SINGLE_TITLE_BOTTOM)
        } else {
            let disc = ASIDE_LEFT + 2. * self.radius * ASIDE_SCALE;
            (
                self.left + disc + ASIDE_LIST_GAP,
                TITLE_HEIGHT + ASIDE_LIST_TOP,
            )
        }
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

/// BT 任务动态管理文件的展开面板状态。
pub(super) struct TorrentFilesPanel {
    id: TaskId,
    files: Option<Result<Vec<solen_app::TorrentFile>, String>>,
    wanted: Vec<i32>,
    applying: bool,
    error: Option<String>,
    _task: Task<()>,
}

/// 已完成点播视频零视频流量补字幕的展开面板状态。
pub(super) struct SubtitleAppendPanel {
    id: TaskId,
    open: bool,
    tracks: Option<Result<Vec<solen_app::AppendableSubtitleTrack>, String>>,
    selected: std::collections::BTreeSet<usize>,
    appending: bool,
    feedback: Option<Result<String, String>>,
    _task: Option<Task<()>>,
}

impl Shell {
    /// 任务 `row` 的舞台：`scene` 为它此刻要填的，放在 `layout`。返回的一层撑满窗口（原点即窗口的原点）。
    pub(super) fn render_stage(
        &self,
        row: &Row,
        scene: Scene,
        stage_thumb: Option<std::sync::Arc<gpui_kit::RenderImage>>,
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
            duplicate,
            show_checksum,
            source_recovery,
            mut acts,
        } = scene;
        let output = self.outputs.get(&row.task.id);
        let editing = output.is_some_and(|d| !d.picks.cloud);
        let stage_width = layout.right - layout.left;
        let wide_start_button = acts.iter().any(|a| match a {
            stage::Act::Start { label, detail, .. } => {
                label.chars().count() + detail.as_ref().map_or(0, |d| d.chars().count()) > 22
            }
            _ => false,
        });
        let has_wide_primary = acts
            .iter()
            .any(|act| matches!(act, stage::Act::ReplaceViaPlugin { .. }));
        let compact_actions = (stage_width < 700. && acts.len() >= 4)
            || (wide_start_button && stage_width < 780.)
            || (has_wide_primary && stage_width < 760. && acts.len() >= 4);
        let drop_start_detail = stage_width < 620.;
        for act in &mut acts {
            if let stage::Act::Start { ready, detail, .. } = act {
                if editing && output.is_some_and(|d| !d.ready()) {
                    *ready = false;
                }
                if drop_start_detail {
                    *detail = None;
                }
            }
        }
        let choosing_stream = matches!(
            &choosing,
            Some(Choosing {
                options: Options::Streams(_),
                ..
            })
        );
        let clip_expanded = self.picks.get(&row.task.id).is_some_and(|p| p.clip_enabled);
        let done_panel_expanded = row.task.status == Status::Done
            && (self
                .subtitle_append
                .as_ref()
                .is_some_and(|p| p.id == row.task.id && p.open)
                || row
                    .task
                    .result
                    .as_ref()
                    .and_then(|r| r.media.as_deref())
                    .is_some_and(|m| m.clip.is_some()));
        let layout = if editing || choosing_stream || done_panel_expanded {
            let radius = (layout.height * 0.105).clamp(72., 106.);
            let top = SINGLE_TITLE_BOTTOM + 8.;
            let share = if clip_expanded || done_panel_expanded {
                0.255
            } else {
                0.295
            };
            Layout {
                radius,
                center: (layout.center.0, (layout.height * share).max(top + radius)),
                ..layout
            }
        } else {
            layout
        };
        let id = row.task.id;
        // 各档列在圆盘（HLS 为最外一环）右边：根据舞台剩余宽度自适应拓宽画质卡片，舞台右边放不下时圆盘往左挪
        let (layout, tier_col_width) = match &choosing {
            Some(Choosing {
                options: Options::Tiers { rings, .. },
                ..
            }) => {
                let extent = rings.iter().map(|(_, ratio)| *ratio).fold(1., f32::max);
                let reach = layout.radius * extent;
                let max_avail = layout.right - layout.left - 2. * reach - TIER_GAP;
                let col_w = max_avail.clamp(TIER_MIN_WIDTH, TIER_MAX_WIDTH);
                let fits = layout.right - col_w - TIER_GAP - reach;
                let x = layout.center.0.min(fits).max(layout.left + reach);
                (
                    Layout {
                        center: (x, layout.center.1),
                        ..layout
                    },
                    col_w,
                )
            }
            _ => (layout, TIER_MIN_WIDTH),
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
        // 单栏里选文件时没有放圆盘的地方
        let disc = (self.preview.is_none() && (at != DiscAt::Aside || !layout.single)).then(|| {
            stage::disc(
                point(px(center.0), px(center.1)),
                radius,
                mode,
                stage::readout(&readout, radius),
                cx,
            )
        });
        // 下半部最高到哪：圆盘（HLS 为最外一环）下方，圆盘让到左上时为窗口底部固定的一块
        let mut reach = radius;
        let mut content: Vec<AnyElement> = Vec::new();
        let mut placed: Vec<AnyElement> = Vec::new();
        if let Some(preview) = &self.preview {
            let width = (radius * 3.56).min(layout.right - layout.left);
            placed.push(
                div()
                    .absolute()
                    .top(px(center.1 - radius))
                    .left(px(center.0 - width * 0.5))
                    .w(px(width))
                    .h(px(2. * radius))
                    .flex()
                    .justify_center()
                    .items_center()
                    .child(preview.element(cx))
                    .into_any_element(),
            );
        }
        let mut deferred_notes = notes;
        if let Some(Choosing {
            options,
            mut groups,
            can_clip,
            missing_required,
        }) = choosing
        {
            if let Some(offer) = stage::offer(row)
                && matches!(
                    offer,
                    solen_app::Offer::Quality(_)
                        | solen_app::Offer::WebQuality(_)
                        | solen_app::Offer::Confirm(solen_app::Recognized::Hls(_))
                )
            {
                let meta = crate::vod_picker::VodMediaMeta::from_offer(
                    offer,
                    &row.task.spec.title,
                    &row.task.spec.url,
                    None,
                    None,
                );
                // 舞台左上与圆盘已展示标题、来源域名和当前档位；仅当来源带有 HTTPS 封面图时补充封面条，释放一屏纵向呼吸空间
                if meta.thumbnail_url.is_some() {
                    content.push(
                        crate::vod_picker::render_media_header(&meta, stage_thumb, false)
                            .into_any_element(),
                    );
                }
            }
            if let Some(ref missing) = missing_required {
                let warn_text = stage::format_missing_required_warning(missing);
                deferred_notes.retain(|n| n.text != warn_text);
                content.push(
                    crate::vod_picker::render_missing_required_banner(missing).into_any_element(),
                );
            }
            match options {
                Options::None => {}
                Options::Tiers { items, rings } => {
                    let extent = rings.iter().map(|(_, ratio)| *ratio).fold(1., f32::max);
                    reach = reach.max(layout.radius * extent);
                    let selected = items.iter().find(|item| item.selected).map(|item| item.at);
                    placed.extend(rings_around(&rings, selected, layout, cx));
                    let left = layout.center.0 + layout.radius * extent + TIER_GAP;
                    if left + tier_col_width <= layout.right {
                        const TIER_GAP_Y: f32 = 4.;
                        const TIER_PAD_Y: f32 = 4.;
                        let row_step = TIER_HEIGHT + TIER_GAP_Y;
                        let min_top = TITLE_HEIGHT + 56.;
                        let bottom = layout.center.1 + layout.radius * extent + 28.;
                        let available = (bottom - min_top).max(TIER_HEIGHT + TIER_PAD_Y * 2.);
                        let total = (items.len() as f32 * row_step - TIER_GAP_Y).max(TIER_HEIGHT)
                            + TIER_PAD_Y * 2.;
                        let needs_scroll = total > available;
                        let viewport_h = if needs_scroll {
                            let visible = ((available - TIER_PAD_Y * 2. + TIER_GAP_Y) / row_step)
                                .floor()
                                .max(1.);
                            (visible * row_step - TIER_GAP_Y + TIER_PAD_Y * 2.).min(available)
                        } else {
                            total + 6.
                        };
                        let top = (layout.center.1 - viewport_h / 2.)
                            .clamp(min_top, (bottom - viewport_h).max(min_top));
                        let list_el = self.options_list(id, items, cx).py(px(TIER_PAD_Y)).h_auto();
                        let list_child: AnyElement = if needs_scroll {
                            list_el
                                .pr(px(6.))
                                .overflow_y_scrollbar()
                                .id(("tiers", id.0 as u64))
                                .into_any_element()
                        } else {
                            list_el.into_any_element()
                        };
                        placed.push(
                            div()
                                .absolute()
                                .left(px(left))
                                .top(px(top))
                                .w(px(tier_col_width))
                                .max_h(px(viewport_h))
                                .flex()
                                .flex_col()
                                .child(list_child)
                                .into_any_element(),
                        );
                    } else {
                        // 圆盘右边放不下：列进内容区
                        content.push(self.options_list(id, items, cx).into_any_element());
                    }
                }
                Options::Files(items) => {
                    let (has_videos, has_junk) = match crate::stage::offer(row) {
                        Some(solen_app::Offer::Files { info, .. }) => (
                            crate::stage::has_video_files(&info.files),
                            crate::stage::has_excludable_junk(&info.files),
                        ),
                        _ => (false, false),
                    };
                    placed.push(
                        self.file_list(id, items, (has_videos, has_junk), layout, cx)
                            .into_any_element(),
                    );
                }
                Options::Streams(items) => {
                    if !groups.is_empty() {
                        content.push(
                            self.groups_row(id, std::mem::take(&mut groups), cx)
                                .into_any_element(),
                        );
                    }
                    content.push(self.options_list(id, items, cx).into_any_element());
                }
            }
            if !deferred_notes.is_empty() {
                content.push(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .children(
                            deferred_notes
                                .drain(..)
                                .map(|note| widgets::note(note.text, note.warn)),
                        )
                        .into_any_element(),
                );
            }
            if output.is_some() {
                groups.retain(|g| !matches!(g.body, GroupBody::Folder(_)));
            }
            if !groups.is_empty() {
                content.push(self.groups_row(id, groups, cx).into_any_element());
            }
            if can_clip
                && let Some(offer) = stage::offer(row)
                && let Some(clip_st) = self.clip_inputs.as_ref().filter(|st| st.id == id)
            {
                let start_input = &clip_st.start;
                let end_input = &clip_st.end;
                let tasks_ref = self.tasks.read(cx);
                let picks = self
                    .picks
                    .get(&id)
                    .filter(|p| p.since == row.since)
                    .cloned()
                    .unwrap_or_else(|| {
                        stage::default_picks(row, offer, Some(tasks_ref.settings()))
                    });
                let total_duration = match offer {
                    solen_app::Offer::Quality(probe)
                    | solen_app::Offer::Confirm(solen_app::Recognized::Hls(probe)) => {
                        let d = format::probe_duration(probe);
                        (!probe.live && !d.is_zero()).then_some(d)
                    }
                    _ => None,
                };
                let validation = picks.clip_validation(offer);
                let has_input_text = !picks.clip_start_text.trim().is_empty()
                    || !picks.clip_end_text.trim().is_empty();
                let entity_toggle = cx.entity();
                let entity_clear = cx.entity();
                let start_for_clear = start_input.clone();
                let end_for_clear = end_input.clone();
                content.push(
                    crate::vod_picker::render_clip_section(
                        crate::vod_picker::ClipSectionSpec {
                            id_prefix: "stage",
                            clip_enabled: picks.clip_enabled,
                            has_input_text,
                            start_input,
                            end_input,
                            validation,
                            total_duration,
                            toward: Toward::Left,
                        },
                        move |window, cx| {
                            entity_toggle.update(cx, |this, cx| {
                                this.pick(id, Pick::ToggleClip, cx);
                                this.sync_output(window, cx);
                            });
                        },
                        move |window, cx| {
                            entity_clear.update(cx, |this, cx| {
                                start_for_clear.update(cx, |s, cx| {
                                    s.set_value(String::new(), window, cx);
                                });
                                end_for_clear.update(cx, |e, cx| {
                                    e.set_value(String::new(), window, cx);
                                });
                                this.pick(
                                    id,
                                    Pick::ClipTimes {
                                        start: String::new(),
                                        end: String::new(),
                                    },
                                    cx,
                                );
                                this.sync_output(window, cx);
                            });
                        },
                    )
                    .into_any_element(),
                );
            }
        }
        if editing {
            content.push(self.output_editor(id, cx).into_any_element());
        }
        if let Some(section) = self.stream_play_section(row, cx) {
            content.push(section.into_any_element());
        }
        if let Some(trouble) = trouble {
            content.push(self.trouble_section(trouble).into_any_element());
        }
        if row.idle() && !row.logging_in() && row.task.can_set_proxy() && row.task.proxy.0.is_some()
        {
            content.push(self.task_proxy_badge(row, cx).into_any_element());
        }
        if source_recovery {
            content.push(self.source_recovery_section(row, cx).into_any_element());
        }
        if let Some(section) = self.postprocess_stage_section(row, cx) {
            content.push(section.into_any_element());
        }
        if !stats.is_empty() {
            let has_done_media = row.task.status == Status::Done
                && row.task.result.as_ref().is_some_and(|r| r.media.is_some());
            let columns = if layout.single {
                stats.len().min(2)
            } else if has_done_media {
                3
            } else {
                stats.len().min(4)
            };
            content.push(
                widgets::stats_with_limit(
                    stats,
                    columns,
                    cx.listener(move |this, _, window, cx| {
                        this.open_task_speed_popover(id, window, cx);
                    }),
                )
                .into_any_element(),
            );
        }
        if let Some(review) = stage::recording_review(row, &self.tasks) {
            content.push(review.into_any_element());
        }
        if !deferred_notes.is_empty() {
            content.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .children(
                        deferred_notes
                            .into_iter()
                            .map(|note| widgets::note(note.text, note.warn)),
                    )
                    .into_any_element(),
            );
        }
        if let Some(section) = self.subtitle_append_section(row, cx) {
            content.push(section.into_any_element());
        }
        if show_checksum {
            content.push(self.checksum_section(row, cx).into_any_element());
        }
        if duplicate.is_some()
            && let Some((_, _, input)) = self
                .duplicate_input
                .as_ref()
                .filter(|(tid, _, _)| *tid == id)
        {
            content.push(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(12.5))
                            .text_color(theme::ink_3())
                            .child(tr!("新文件名", "新檔案名稱", "New file name")),
                    )
                    .child(
                        widgets::input_frame()
                            .flex_1()
                            .child(Input::new(input).appearance(false)),
                    )
                    .into_any_element(),
            );
        }
        if !files.is_empty() {
            content.push(cloud_files(files, &self.cloud_scroll).into_any_element());
        }
        if let Some(section) = self.torrent_controls_section(row, cx) {
            content.push(section.into_any_element());
        }
        if diagnose && let Some(section) = self.diagnosis_section(row, cx) {
            content.push(section.into_any_element());
        }
        if (layout.single || compact_actions) && !editing {
            content.push(stage::record(row).into_any_element());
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
        let compact_unconfirmed = source_recovery && row.unconfirmed_source.is_some();
        let below_disc_gap = if editing || done_panel_expanded || compact_unconfirmed {
            16.
        } else {
            BELOW_DISC
        };
        let below_top = match at {
            DiscAt::Aside => layout.height - BOTTOM - ASIDE_BELOW,
            DiscAt::Stage { .. } => center.1 + reach + below_disc_gap,
        };
        let show_stream_split = (can_stream_in_progress(row)
            || (matches!(row.task.status, Status::Running | Status::Paused)
                && self.player.read(cx).is_playing(row.task.id)))
            && !editing
            && !choosing_stream
            && !acts
                .iter()
                .any(|a| matches!(a, stage::Act::Do(solen_app::Action::Play, _)));
        let has_primary_act = acts.iter().any(|a| {
            matches!(
                a,
                stage::Act::Do(_, stage::Rank::Primary)
                    | stage::Act::Start { .. }
                    | stage::Act::RecheckOutput
                    | stage::Act::ReplaceFromSourcePage { primary: true }
                    | stage::Act::ReplaceViaPlugin { primary: true, .. }
                    | stage::Act::OpenDiskAccessSettings { primary: true }
                    | stage::Act::RecheckDiskAccess { primary: true }
                    | stage::Act::RelaunchForDiskAccess { primary: true }
                    | stage::Act::ReconfigureClip { .. }
                    | stage::Act::DownloadWebView2
            )
        });
        let mut foot_buttons: Vec<AnyElement> = Vec::with_capacity(acts.len() + 1);
        let insert_split_at = acts.len().saturating_sub(1);
        for (idx, act) in acts.into_iter().enumerate() {
            if show_stream_split && idx == insert_split_at {
                foot_buttons.push(self.render_play_split_button(
                    row,
                    false,
                    !has_primary_act,
                    false,
                    cx,
                ));
            }
            foot_buttons.push(self.act(row, act, cx));
        }
        if show_stream_split && foot_buttons.is_empty() {
            foot_buttons.push(self.render_play_split_button(
                row,
                false,
                !has_primary_act,
                false,
                cx,
            ));
        }
        let below = div()
            .absolute()
            .left(px(layout.left))
            .right(px(layout.margin()))
            .top(px(below_top))
            .bottom(px(BOTTOM))
            .flex()
            .flex_col()
            .justify_end()
            .gap(px(
                if editing || done_panel_expanded || compact_unconfirmed {
                    10.
                } else {
                    20.
                },
            ))
            .when(
                !(editing || choosing_stream) || layout.height >= 800.,
                |col| col.child(widgets::steps(steps, now).flex_none()),
            )
            .when(!content.is_empty(), |below| {
                below.child(
                    // 内容矮时按内容的高，高时在里面滚动，右边留出滚动条的位置
                    div()
                        .h_auto()
                        .pr(px(14.))
                        .flex()
                        .flex_col()
                        .gap(px(if editing || done_panel_expanded {
                            9.
                        } else {
                            16.
                        }))
                        .children(content)
                        .overflow_y_scrollbar()
                        .id(("stage-content", id.0 as u64)),
                )
            })
            .child(div().flex_none().h(px(1.)).bg(theme::rule()))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_end()
                    .justify_end()
                    .gap(px(24.))
                    .when(!layout.single && !compact_actions, |foot| {
                        foot.child(stage::record(row).flex_1().min_w_0())
                    })
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .max_w_full()
                            .items_center()
                            .gap(px(10.))
                            .when(compact_actions, |bar| bar.flex_wrap().justify_end())
                            .children(foot_buttons),
                    ),
            );
        let proxy_panel = self.task_proxy_panel(row, layout, below_top, cx);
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
                    .right(px(layout.margin()))
                    // 单栏时下半部矮，从标题块下面起
                    .top(px(if layout.single {
                        SINGLE_TITLE_BOTTOM
                    } else {
                        below_top
                    }))
                    .bottom(px(BOTTOM))
                    .p(px(20.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .rounded(px(widgets::CONTAINER_RADIUS))
                    .bg(theme::bg())
                    .border_1()
                    .border_color(theme::outline())
                    .child(widgets::caption(tr!("请求头", "請求標頭", "Headers")))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .child(editor.clone())
                            .overflow_y_scrollbar(),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(10.))
                            .child(
                                Button::new(
                                    "headers-cancel",
                                    tr!("取消", "取消", "Cancel"),
                                    Kind::Text,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.editing_headers = None;
                                        this.sync_clipboard_baseline_if_enabled(cx);
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                Button::new("headers-save", save_label(row), Kind::Primary)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_stage_headers(window, cx)
                                    })),
                            ),
                    )
            });
        let parent_batch = self.active_parent_batch(row.task.id, cx);
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .child(self.stage_ground(layout))
            .when(layout.single, |stage| {
                stage.child(self.back_to_list(id, layout.left, cx))
            })
            .when(!layout.single, |stage| match parent_batch.clone() {
                Some((bid, btitle)) => stage.child(self.back_to_batch_button(
                    bid,
                    btitle,
                    layout.left,
                    TITLE_HEIGHT + 12.,
                    cx,
                )),
                None => stage.child(self.back_to_home_button(layout.left, TITLE_HEIGHT + 12., cx)),
            })
            .child(title(row, layout, !layout.single))
            .children(placed)
            .children(disc)
            // 改请求头或改任务代理的盖层面板开着时不画下半部
            .map(|stage| match headers.or(proxy_panel) {
                Some(panel) => stage.child(panel),
                None => stage.child(below),
            })
    }

    /// 一列可选的（各档、各条流）：复用统一选轨列表组件（含悬停原始技术地址 Tooltip 与键盘焦点激活）。
    fn options_list(&self, id: TaskId, items: Vec<Item>, cx: &Context<Self>) -> Div {
        let entity = cx.entity();
        crate::vod_picker::render_options_list("stage", items, Toward::Left, move |at, _, cx| {
            entity.update(cx, |this, cx| this.pick(id, Pick::Tier(at), cx));
        })
    }

    /// 内容区里的几组选项：复用统一选轨芯片组组件。
    fn groups_row(&self, id: TaskId, groups: Vec<Group>, cx: &Context<Self>) -> Div {
        let entity_pick = cx.entity();
        let entity_folder = cx.entity();
        crate::vod_picker::render_groups_row(
            "stage",
            groups,
            Toward::Left,
            move |pick, _, cx| {
                entity_pick.update(cx, |this, cx| this.pick(id, pick, cx));
            },
            move |_, cx| {
                entity_folder.update(cx, |this, cx| this.pick_folder(id, cx));
            },
        )
    }

    /// 舞台的底：点舞台上没有控件的地方，键盘焦点落到舞台上（上下键换一档，见 keys）。
    pub(super) fn stage_ground(&self, layout: Layout) -> impl IntoElement {
        div()
            .id("stage")
            .track_focus(&self.stage_focus)
            .absolute()
            .left(px(layout.left))
            .right(px(layout.margin()))
            .top(px(TITLE_HEIGHT))
            .bottom_0()
    }

    /// 若当前单任务由某个现存批次下钻进入（或属于某个现存批次且记下了返回标记），返回 `(批次编号, 批次名)`。
    pub(super) fn active_parent_batch(
        &self,
        task_id: TaskId,
        cx: &gpui_kit::App,
    ) -> Option<(solen_app::BatchId, String)> {
        let bid = self.return_to_batch?;
        let tasks = self.tasks.read(cx);
        let batch = tasks.batch(bid)?;
        let related = tasks
            .row(task_id)
            .is_some_and(|r| r.task.batch_id == Some(bid))
            || batch
                .items
                .iter()
                .any(|i| i.task_id == Some(task_id) || matches!(i.duplicate, solen_app::BatchDuplicate::ExistingTask { task_id: tid, .. } if tid == task_id));
        related.then(|| (bid, batch.title.clone()))
    }

    pub(super) fn back_to_batch_button(
        &self,
        batch_id: solen_app::BatchId,
        batch_title: String,
        left: f32,
        top: f32,
        cx: &Context<Self>,
    ) -> Div {
        div().absolute().left(px(left)).top(px(top)).child(
            Button::new("back-to-batch", format!("‹ {batch_title}"), Kind::Secondary)
                .size(Size::Small)
                .max_w(px(260.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.return_to_batch = None;
                    this.select_batch(batch_id, super::list::By::Click, cx);
                })),
        )
    }

    /// 双栏舞台左上角克制清晰的「返回新建下载」入口。
    pub(super) fn back_to_home_button(&self, left: f32, top: f32, cx: &Context<Self>) -> Div {
        div().absolute().left(px(left)).top(px(top)).child(
            Button::new(
                "back-to-home",
                tr!("‹ 返回新建下载", "‹ 返回新增下載", "‹ New download"),
                Kind::Secondary,
            )
            .size(Size::Small)
            .on_click(cx.listener(|this, _, window, cx| {
                this.show_home_stage(false, window, cx);
            })),
        )
    }

    /// 单栏时标题块上面的一行：若从批次下钻则返回批次，否则返回任务列表，旁边写另外有几个任务等用户。
    pub(super) fn back_to_list(&self, id: TaskId, left: f32, cx: &Context<Self>) -> Div {
        let parent_batch = self.active_parent_batch(id, cx);
        let others = self
            .tasks
            .read(cx)
            .rows()
            .iter()
            .filter(|row| row.task.id != id && row.needs_user())
            .count();
        let back_btn = match parent_batch {
            Some((bid, btitle)) => Button::new(
                "back-to-parent-batch",
                format!("‹ {btitle}"),
                Kind::Secondary,
            )
            .size(Size::Small)
            .max_w(px(240.))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.return_to_batch = None;
                this.select_batch(bid, super::list::By::Click, cx);
            })),
            None => Button::new(
                "back-to-list",
                tr!("‹ 任务", "‹ 任務", "‹ Tasks"),
                Kind::Secondary,
            )
            .size(Size::Small)
            .on_click(cx.listener(|this, _, _, cx| {
                this.viewing = false;
                cx.notify();
            })),
        };
        div()
            .absolute()
            .left(px(left))
            .top(px(BACK_TOP))
            .flex()
            .items_center()
            .gap(px(12.))
            .child(back_btn)
            .when(others > 0, |line| {
                line.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::warn())
                        .child(tr_format!(
                            "{others} 个等你处理",
                            "{others} 個等你處理",
                            "{others} need attention"
                        )),
                )
            })
    }

    /// 种子里的文件：上面是快捷筛选（全选、仅视频、排除小杂项、全不选），下面按行列出（上千个文件时只画看得见的行），点一行勾上或去掉。
    fn file_list(
        &self,
        id: TaskId,
        items: Vec<FileItem>,
        (has_videos, has_junk): (bool, bool),
        layout: Layout,
        cx: &Context<Self>,
    ) -> Div {
        let (left, top) = layout.files();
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
                        .pl(px(12.))
                        .pr(px(22.))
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
            .right(px(layout.margin()))
            .top(px(top))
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
                    .child(widgets::caption(tr!("文件", "檔案", "File")).flex_1())
                    .child(
                        Button::new("all-files", tr!("全选", "全選", "Select all"), Kind::Text)
                            .size(Size::Small)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.pick(id, Pick::AllFiles(true), cx)
                            })),
                    )
                    .child(
                        Button::new(
                            "only-videos",
                            tr!("仅视频", "僅影片", "Videos only"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .disabled(!has_videos)
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.pick(id, Pick::OnlyVideos, cx)),
                        ),
                    )
                    .child(
                        Button::new(
                            "exclude-junk",
                            tr!("排除小杂项", "排除小雜項", "Exclude small junk"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .disabled(!has_junk)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.pick(id, Pick::ExcludeSmallJunk, cx)
                        })),
                    )
                    .child(
                        Button::new(
                            "no-files",
                            tr!("全不选", "全不選", "Deselect all"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.pick(id, Pick::AllFiles(false), cx)
                        })),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(rows.track_scroll(&self.files_scroll))
                    .vertical_scrollbar(&self.files_scroll),
            )
    }

    /// 失败的原因与怎么办（插件入口统一收归底栏操作区）。
    fn trouble_section(&self, trouble: Trouble) -> Div {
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
            .when_some(trouble.warning, |section, warning| {
                section.child(
                    div()
                        .text_size(px(13.))
                        .line_height(px(20.))
                        .text_color(theme::warn())
                        .child(warning),
                )
            })
    }

    /// 换源输入框与核对结果。
    fn source_recovery_section(&self, row: &Row, cx: &Context<Self>) -> Div {
        let id = row.task.id;
        let mut section = div().flex().flex_col().gap(px(8.));
        if let Some(unconfirmed) = &row.unconfirmed_source {
            let lang = crate::i18n::current();
            let reasons = unconfirmed.reasons.iter().map(|item| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(widgets::dot(theme::warn(), 5.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .line_height(px(18.))
                            .text_color(theme::ink())
                            .child(item.text(lang)),
                    )
            });
            let save_as = &unconfirmed.suggested_save_as;
            let footer_note = if unconfirmed.downloaded_bytes > 0 {
                let kept = format::bytes(unconfirmed.downloaded_bytes);
                tr_format!(
                    "已下的 {kept} 保留。重新下载另存为 {save_as}，不删已下的部分。",
                    "已下的 {kept} 保留。重新下載另存為 {save_as}，不刪已下的部分。",
                    "Kept {kept}. Redownloading saves as {save_as} without deleting existing data."
                )
            } else {
                tr_format!(
                    "重新下载将另存为 {save_as}，原任务保持不变。",
                    "重新下載將另存為 {save_as}，原任務保持不變。",
                    "Redownloading saves as {save_as} and leaves this task untouched."
                )
            };
            section = section
                .child(
                    div().flex().items_baseline().gap(px(10.)).child(
                        div()
                            .flex_none()
                            .text_size(px(16.))
                            .line_height(px(22.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(tr!(
                                "新地址核对结果",
                                "新位址核對結果",
                                "New link verification"
                            )),
                    ),
                )
                .child(
                    div()
                        .py(px(10.))
                        .px(px(14.))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .rounded(px(widgets::CONTAINER_RADIUS))
                        .border_1()
                        .border_color(theme::alpha(theme::warn(), 0.35))
                        .bg(theme::alpha(theme::warn(), 0.06))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .line_height(px(18.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::warn())
                                .child(tr!(
                                    "无法确认是同一个文件",
                                    "無法確認是同一個檔案",
                                    "Cannot confirm this is the same file"
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_x(px(20.))
                                .gap_y(px(3.))
                                .children(reasons),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .line_height(px(17.))
                                .text_color(theme::ink_3())
                                .child(footer_note),
                        ),
                );
        }

        if let Some((_, input)) = self.replace_input.as_ref().filter(|(tid, _)| *tid == id) {
            let label = if row.unconfirmed_source.is_some() {
                tr!("换一个地址", "換一個位址", "Try another link")
            } else {
                tr!("粘贴新地址", "貼上新位址", "Paste new link")
            };
            let shell_weak = cx.entity().downgrade();
            let input_clone = input.clone();
            section =
                section.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(12.5))
                                .text_color(theme::ink_3())
                                .child(label),
                        )
                        .child(widgets::input_frame().flex_1().child(
                            Input::new(input).appearance(false).on_paste(
                                move |item, window, cx| {
                                    let raw = item.text();
                                    if let Some(raw) = &raw {
                                        crate::clipboard::mark_consumed(raw);
                                    }
                                    let Some(text) = raw
                                        .filter(|t| !t.trim().is_empty())
                                        .filter(|_| widgets::pastes_over(&input_clone, cx))
                                    else {
                                        return false;
                                    };
                                    shell_weak
                                        .update(cx, |this, cx| {
                                            this.paste_into_replace_input(id, text, window, cx);
                                        })
                                        .is_ok()
                                },
                            ),
                        )),
                );
            let has_saved_bytes = row
                .unconfirmed_source
                .as_ref()
                .is_some_and(|u| u.downloaded_bytes > 0)
                || match &row.disk {
                    crate::tasks::Disk::Read(Some(hs_m3u8_core::Saved::File(f))) => f.bytes > 0,
                    crate::tasks::Disk::Web(b) => *b > 0,
                    _ => false,
                };
            if has_saved_bytes {
                let strict = self.replace_strict_full;
                section =
                    section.child(div().flex().items_center().gap(px(8.)).child(widgets::chip(
                        "replace-strict-full",
                        tr!(
                            "全量核对已下数据",
                            "全量核對已下資料",
                            "Verify all saved bytes"
                        ),
                        strict,
                        Toward::Left,
                        cx.listener(|this, _, _, cx| {
                            this.replace_strict_full = !this.replace_strict_full;
                            cx.notify();
                        }),
                    )));
            }
        }

        if let Some((_, reason)) = self.replace_error.as_ref().filter(|(tid, _)| *tid == id) {
            section = section.child(widgets::error_text(reason.clone()).text_size(px(12.)));
        }
        section
    }

    /// 完成页的单文件哈希与实时核对区域（稿 R1）。
    fn checksum_section(&self, row: &Row, cx: &Context<Self>) -> Div {
        let id = row.task.id;
        if let Some((done, total)) = row.checksum_progress {
            let pct = (done.min(total) * 100).checked_div(total).unwrap_or(0) as u32;
            return div()
                .flex()
                .items_center()
                .gap(px(12.))
                .text_size(px(13.))
                .child(
                    div()
                        .w(px(64.))
                        .flex_none()
                        .text_color(theme::ink_3())
                        .child(tr!("校验", "驗證", "Checksum")),
                )
                .child(div().text_color(theme::ink_2()).child(tr_format!(
                    "校验中 {pct}%",
                    "驗證中 {pct}%",
                    "Verifying {pct}%"
                )));
        }
        let checksums = &row.task.checksums;
        if checksums.is_empty() {
            return div();
        }
        let verify_input = self
            .checksum_input
            .as_ref()
            .filter(|(tid, _)| *tid == id)
            .map(|(_, input)| input.clone());
        let typed = verify_input
            .as_ref()
            .map(|input| input.read(cx).value().trim().to_owned())
            .unwrap_or_default();
        let verdict_el = match solen_app::compare_checksum(checksums, typed.as_str()) {
            ChecksumMatch::Empty => None,
            ChecksumMatch::Matched(_) => Some(
                div()
                    .flex_none()
                    .text_size(px(12.5))
                    .text_color(theme::accent())
                    .child(tr!("✓ 一致", "✓ 一致", "✓ Match")),
            ),
            ChecksumMatch::Mismatched(_) => Some(
                div()
                    .flex_none()
                    .text_size(px(12.5))
                    .text_color(theme::warn())
                    .child(tr!("不一致", "不一致", "Mismatch")),
            ),
            ChecksumMatch::Pending(_) => Some(
                div()
                    .flex_none()
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .child(tr!("未计算该算法", "未計算該演算法", "Not computed")),
            ),
            ChecksumMatch::Invalid => Some(
                div()
                    .flex_none()
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .child(tr!(
                        "输入完整 SHA-256 或 MD5",
                        "輸入完整 SHA-256 或 MD5",
                        "Enter SHA-256 or MD5"
                    )),
            ),
        };

        let mut col = div().flex().flex_col().gap(px(8.));
        if let Some(sha256) = &checksums.sha256 {
            col = col.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(13.))
                    .child(
                        div()
                            .w(px(64.))
                            .flex_none()
                            .text_color(theme::ink_3())
                            .child("SHA-256"),
                    )
                    .child(
                        widgets::mono(div())
                            .text_color(theme::ink())
                            .child(format::checksum_short(sha256)),
                    )
                    .child(widgets::copy_link("copy-sha256", sha256.clone()))
                    .when_some(verify_input, |line, input| {
                        line.child(div().w(px(16.)).flex_none())
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(theme::ink_3())
                                    .child(tr!("核对", "核對", "Verify")),
                            )
                            .child(
                                widgets::input_frame()
                                    .w(px(210.))
                                    .h(px(30.))
                                    .child(Input::new(&input).appearance(false)),
                            )
                            .children(verdict_el)
                    }),
            );
        }
        if let Some(md5) = &checksums.md5 {
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(13.))
                    .child(
                        div()
                            .w(px(64.))
                            .flex_none()
                            .text_color(theme::ink_3())
                            .child("MD5"),
                    )
                    .child(
                        widgets::mono(div())
                            .text_color(theme::ink())
                            .child(format::checksum_short(md5)),
                    )
                    .child(widgets::copy_link("copy-md5", md5.clone())),
            );
        }
        col
    }

    /// 已定稿 BT 任务的顺序下载、首尾块优先开关与动态增删文件面板。
    pub(super) fn torrent_controls_section(&self, row: &Row, cx: &Context<Self>) -> Option<Div> {
        let spec = row.task.spec.torrent()?;
        let id = row.task.id;
        let sequential = spec.sequential;
        let first_last = spec.prioritize_first_last;
        let can_edit_files = !row.task.seeding
            && matches!(
                row.task.status,
                Status::Running
                    | Status::Paused
                    | Status::Queued
                    | Status::Failed(_)
                    | Status::Done
            );
        let panel = self.torrent_files.as_ref().filter(|p| p.id == id);
        let opt_err = self
            .torrent_options_error
            .as_ref()
            .filter(|(tid, _)| *tid == id)
            .map(|(_, msg)| widgets::error_text(msg.clone()));

        let mut bar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(widgets::chip(
                "bt-sequential",
                tr!("顺序下载", "順序下載", "Sequential"),
                sequential,
                Toward::Right,
                cx.listener(move |this, _, _, cx| {
                    this.toggle_torrent_options(id, Some(!sequential), None, cx);
                }),
            ))
            .child(widgets::chip(
                "bt-first-last",
                tr!("首尾块优先", "首尾塊優先", "First & last pieces"),
                first_last,
                Toward::Right,
                cx.listener(move |this, _, _, cx| {
                    this.toggle_torrent_options(id, None, Some(!first_last), cx);
                }),
            ));
        if can_edit_files {
            let open_label = if panel.is_some() {
                tr!("收起文件", "收起檔案", "Hide files")
            } else {
                tr!("管理文件", "管理檔案", "Manage files")
            };
            bar = bar.child(
                Button::new("bt-manage-files", open_label, Kind::Secondary)
                    .size(Size::Small)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_torrent_files_panel(id, cx);
                    })),
            );
        }

        let mut col = div()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(8.))
            .child(widgets::caption(tr!(
                "BT 策略与文件",
                "BT 策略與檔案",
                "BT options & files"
            )))
            .child(bar)
            .children(opt_err);

        if let Some(panel) = panel {
            let panel_body: AnyElement =
                match &panel.files {
                    None => widgets::note(
                        tr!("正在读取文件列表…", "正在讀取檔案清單…", "Loading files…"),
                        false,
                    )
                    .into_any_element(),
                    Some(Err(reason)) => widgets::error_text(reason.clone()).into_any_element(),
                    Some(Ok(files)) => {
                        let selected_count = panel.wanted.len();
                        let list = div().flex().flex_col().gap(px(4.)).w_full().children(
                            files.iter().map(|file| {
                                let idx = file.index;
                                let checked = panel.wanted.contains(&idx);
                                let pct = if file.size > 0 {
                                    ((file.done.min(file.size) as f64 / file.size as f64) * 100.0)
                                        .floor() as u64
                                } else {
                                    100
                                };
                                let prefix = if checked { "[x] " } else { "[ ] " };
                                let label = format!(
                                    "{prefix}{} ({}, {pct}%)",
                                    file.path,
                                    crate::format::bytes(file.size)
                                );
                                widgets::chip(
                                    ("bt-file", idx as usize),
                                    label,
                                    checked,
                                    Toward::Right,
                                    cx.listener(move |this, _, _, cx| {
                                        this.toggle_torrent_file(id, idx, cx);
                                    }),
                                )
                            }),
                        );
                        let apply_label = tr_format!(
                            "应用更改（已选 {selected_count}）",
                            "套用變更（已選 {selected_count}）",
                            "Apply ({selected_count} selected)"
                        );
                        let actions = div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                Button::new(
                                    "bt-files-all",
                                    tr!("全选", "全選", "Select all"),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.select_all_torrent_files(id, cx);
                                    },
                                )),
                            )
                            .child(
                                Button::new("bt-files-apply", apply_label, Kind::Primary)
                                    .size(Size::Small)
                                    .disabled(selected_count == 0 || panel.applying)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.apply_torrent_files(id, cx);
                                    })),
                            );
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .w_full()
                            .child(list)
                            .child(actions)
                            .children(panel.error.clone().map(widgets::error_text))
                            .into_any_element()
                    }
                };
            col = col.child(panel_body);
        }
        Some(col)
    }

    fn subtitle_append_section(&self, row: &Row, cx: &Context<Self>) -> Option<Div> {
        if !solen_app::can_append_subtitles(&row.task)
            || !row.idle()
            || row.present.as_ref().is_none_or(|p| p.shown.is_none())
        {
            return None;
        }
        let id = row.task.id;
        let panel = self.subtitle_append.as_ref().filter(|p| p.id == id);
        let is_open = panel.is_some_and(|p| p.open);
        let feedback = panel.and_then(|p| p.feedback.clone());

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(12.5))
                    .text_color(theme::ink_2())
                    .child(tr!(
                        "零视频流量追加外挂字幕（仅读取来源字幕分片，0 B 视频流量）",
                        "零視訊流量追加外掛字幕（僅讀取來源字幕片段，0 B 視訊流量）",
                        "Zero-video-traffic subtitle backfill (fetches subtitle segments only, 0 B video)"
                    )),
            )
            .child(
                Button::new(
                    "toggle-append-subtitles",
                    if is_open {
                        tr!("收起", "收合", "Hide")
                    } else {
                        tr!("补充字幕", "補充字幕", "Add subtitles")
                    },
                    Kind::Secondary,
                )
                .size(Size::Small)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_subtitle_append_panel(id, cx);
                })),
            );

        let mut col = div()
            .p(px(12.))
            .rounded(px(CONTROL_RADIUS))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(header);

        if let Some(panel) = panel.filter(|p| p.open) {
            let body: AnyElement = match &panel.tracks {
                None => div()
                    .text_size(px(12.5))
                    .text_color(theme::ink_3())
                    .child(tr!(
                        "正在核对来源清单与可用字幕轨…",
                        "正在核對來源清單與可用字幕軌…",
                        "Checking source manifest for available subtitle tracks…"
                    ))
                    .into_any_element(),
                Some(Err(reason)) => div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(widgets::note(reason.clone(), true))
                    .child(
                        div().child(
                            Button::new(
                                "retry-probe-append-subs",
                                tr!("重试探测", "重試探測", "Retry"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.probe_subtitle_append_tracks(id, cx);
                                },
                            )),
                        ),
                    )
                    .into_any_element(),
                Some(Ok(tracks)) if tracks.is_empty() => widgets::note(
                    tr!(
                        "来源主播放列表中未声明独立字幕轨",
                        "來源主播放清單中未宣告獨立字幕軌",
                        "Source manifest declares no subtitle tracks"
                    ),
                    false,
                )
                .into_any_element(),
                Some(Ok(tracks)) => {
                    let addable_count = tracks
                        .iter()
                        .filter(|t| t.supported && !t.already_downloaded)
                        .count();
                    let downloaded_any = tracks.iter().any(|t| t.already_downloaded);
                    let unsupported_any =
                        tracks.iter().any(|t| !t.supported && !t.already_downloaded);
                    let chips = tracks.iter().enumerate().map(|(at, track)| {
                        let mut label = track
                            .name
                            .clone()
                            .or_else(|| track.language.clone())
                            .unwrap_or_else(|| {
                                tr_format!("字幕 {}", "字幕 {}", "Subtitle {}", track.index + 1)
                            });
                        if let Some(lang) = &track.language
                            && track
                                .name
                                .as_ref()
                                .is_some_and(|n| !n.eq_ignore_ascii_case(lang))
                        {
                            label = format!("{label} ({lang})");
                        }
                        if !track.format_label.is_empty() {
                            label = format!("{label} · {}", track.format_label);
                        }
                        if track.forced {
                            label =
                                tr_format!("{label} · 强制", "{label} · 強制", "{label} · Forced");
                        }
                        let chip_id = ("append-sub-chip", at);
                        if !track.supported {
                            widgets::chip_disabled(
                                chip_id,
                                tr_format!(
                                    "{label} · 格式不支持",
                                    "{label} · 格式不支援",
                                    "{label} · Unsupported"
                                ),
                            )
                        } else if track.already_downloaded {
                            widgets::chip_disabled(
                                chip_id,
                                tr_format!(
                                    "{label} · 已下载",
                                    "{label} · 已下載",
                                    "{label} · Downloaded"
                                ),
                            )
                        } else {
                            let idx = track.index;
                            let checked = panel.selected.contains(&idx);
                            widgets::chip(
                                chip_id,
                                label,
                                checked,
                                Toward::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.toggle_appendable_subtitle_track(id, idx, cx);
                                }),
                            )
                        }
                    });

                    let selected_count = panel.selected.len();
                    let appending = panel.appending;
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .child(div().flex().flex_wrap().gap(px(8.)).children(chips))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .when(addable_count >= 2, |left| {
                                            left.child(
                                                Button::new(
                                                    "append-subs-select-all",
                                                    tr!(
                                                        "全选可新增",
                                                        "全選可新增",
                                                        "Select all new"
                                                    ),
                                                    Kind::Text,
                                                )
                                                .size(Size::Small)
                                                .disabled(appending)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.select_all_new_appendable_subtitles(
                                                        id, cx,
                                                    );
                                                })),
                                            )
                                        })
                                        .when(addable_count == 0, |left| {
                                            let zero_hint = match (downloaded_any, unsupported_any) {
                                                (false, true) => tr!(
                                                    "来源中的字幕轨格式暂不支持提取为 .srt",
                                                    "來源中的字幕軌格式暫不支援擷取為 .srt",
                                                    "Subtitle tracks in source use unsupported formats"
                                                ),
                                                (true, true) => tr!(
                                                    "可提取的字幕轨均已下载，其余格式暂不支持",
                                                    "可擷取的字幕軌均已下載，其餘格式暫不支援",
                                                    "All supported subtitle tracks are already downloaded"
                                                ),
                                                _ => tr!(
                                                    "全部可用字幕轨均已下载",
                                                    "全部可用字幕軌均已下載",
                                                    "All available subtitle tracks are already downloaded"
                                                ),
                                            };
                                            left.child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(theme::ink_3())
                                                    .child(zero_hint),
                                            )
                                        }),
                                )
                                .child(
                                    Button::new(
                                        "submit-append-subtitles",
                                        if appending {
                                            tr!(
                                                "正在拉取字幕…",
                                                "正在拉取字幕…",
                                                "Downloading subtitles…"
                                            )
                                            .to_owned()
                                        } else if selected_count > 0 {
                                            tr_format!(
                                                "下载所选字幕 ({selected_count}) · .srt",
                                                "下載所選字幕 ({selected_count}) · .srt",
                                                "Download subtitles ({selected_count}) · .srt"
                                            )
                                        } else {
                                            tr!(
                                                "选择要补充的字幕",
                                                "選擇要補充的字幕",
                                                "Select subtitles to add"
                                            )
                                            .to_owned()
                                        },
                                        Kind::Primary,
                                    )
                                    .size(Size::Small)
                                    .disabled(appending || selected_count == 0)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.submit_subtitle_append(id, cx);
                                    })),
                                ),
                        )
                        .into_any_element()
                }
            };
            col = col.child(body);
        }

        if let Some(fb) = feedback {
            col = col.child(match fb {
                Ok(msg) => widgets::note(msg, false),
                Err(err) => widgets::note(err, true),
            });
        }
        Some(col)
    }

    pub(super) fn set_subtitle_append_panel_open(
        &mut self,
        id: TaskId,
        open: bool,
        cx: &mut Context<Self>,
    ) {
        if open {
            let already_open = self
                .subtitle_append
                .as_ref()
                .is_some_and(|p| p.id == id && p.open);
            if !already_open {
                self.probe_subtitle_append_tracks(id, cx);
            }
        } else if let Some(panel) = &mut self.subtitle_append
            && panel.id == id
        {
            panel.open = false;
            cx.notify();
        }
    }

    fn toggle_subtitle_append_panel(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.subtitle_append
            && panel.id == id
        {
            panel.open = !panel.open;
            let need_probe = panel.open && panel.tracks.is_none() && panel._task.is_none();
            if need_probe {
                self.probe_subtitle_append_tracks(id, cx);
            } else {
                cx.notify();
            }
            return;
        }
        self.probe_subtitle_append_tracks(id, cx);
    }

    fn probe_subtitle_append_tracks(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let handle = self.tasks.read(cx).service().probe_appendable_subtitles(id);
        let task = cx.spawn(async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(tracks)) => Ok(tracks),
                Ok(Err(error)) => Err(crate::i18n::error(&error)),
                Err(join) => Err(join.to_string()),
            };
            let _gone = this.update(cx, |this, cx| {
                if let Some(panel) = &mut this.subtitle_append
                    && panel.id == id
                {
                    let mut preselect = std::collections::BTreeSet::new();
                    if let Ok(tracks) = &result {
                        for t in tracks {
                            if t.supported && !t.already_downloaded && preselect.is_empty() {
                                preselect.insert(t.index);
                            }
                        }
                    }
                    panel.selected = preselect;
                    panel.tracks = Some(result);
                    panel._task = None;
                    cx.notify();
                }
            });
        });
        self.subtitle_append = Some(SubtitleAppendPanel {
            id,
            open: true,
            tracks: None,
            selected: std::collections::BTreeSet::new(),
            appending: false,
            feedback: None,
            _task: Some(task),
        });
        cx.notify();
    }

    fn toggle_appendable_subtitle_track(
        &mut self,
        id: TaskId,
        sub_idx: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self
            .subtitle_append
            .as_mut()
            .filter(|p| p.id == id && !p.appending)
        else {
            return;
        };
        if !panel.selected.remove(&sub_idx) {
            panel.selected.insert(sub_idx);
        }
        panel.feedback = None;
        cx.notify();
    }

    fn select_all_new_appendable_subtitles(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let Some(panel) = self
            .subtitle_append
            .as_mut()
            .filter(|p| p.id == id && !p.appending)
        else {
            return;
        };
        if let Some(Ok(tracks)) = &panel.tracks {
            panel.selected = tracks
                .iter()
                .filter(|t| t.supported && !t.already_downloaded)
                .map(|t| t.index)
                .collect();
            panel.feedback = None;
            cx.notify();
        }
    }

    fn submit_subtitle_append(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let Some(panel) = self
            .subtitle_append
            .as_mut()
            .filter(|p| p.id == id && !p.appending && !p.selected.is_empty())
        else {
            return;
        };
        let subtitles: Vec<usize> = panel.selected.iter().copied().collect();
        panel.appending = true;
        panel.feedback = None;
        let appended_indices = panel.selected.clone();
        let handle = self.tasks.read(cx).service().append_subtitles(
            id,
            solen_app::AppendSubtitles {
                subtitles,
                delivery: solen_app::SubtitleDelivery::SidecarSrt,
            },
        );
        let task = cx.spawn(async move |this, cx| {
            let outcome = match handle.await {
                Ok(Ok(out)) => Ok(out),
                Ok(Err(error)) => Err(crate::i18n::error(&error)),
                Err(join) => Err(join.to_string()),
            };
            let _gone = this.update(cx, |this, cx| {
                match outcome {
                    Ok(out) => {
                        let files_count = out.subtitle_files.len();
                        let cues_count = out.cues;
                        this.tasks.update(cx, |tasks, cx| {
                            tasks.record_subtitles_appended(id, files_count, cues_count, cx);
                        });
                        if let Some(panel) = &mut this.subtitle_append
                            && panel.id == id
                        {
                            panel.appending = false;
                            panel._task = None;
                            panel.selected.clear();
                            if let Some(Ok(tracks)) = &mut panel.tracks {
                                for t in tracks {
                                    if appended_indices.contains(&t.index) {
                                        t.already_downloaded = true;
                                    }
                                }
                            }
                            let names: Vec<String> = out
                                .subtitle_files
                                .iter()
                                .filter_map(|p| {
                                    p.file_name().map(|n| n.to_string_lossy().into_owned())
                                })
                                .collect();
                            panel.feedback = Some(Ok(tr_format!(
                                "已写入 {files_count} 个外挂字幕（{cues_count} 条）：{}",
                                "已寫入 {files_count} 個外掛字幕（{cues_count} 條）：{}",
                                "Saved {files_count} sidecar subtitle(s) ({cues_count} cues): {}",
                                names.join(", ")
                            )));
                        }
                    }
                    Err(err) => {
                        if let Some(panel) = &mut this.subtitle_append
                            && panel.id == id
                        {
                            panel.appending = false;
                            panel._task = None;
                            panel.feedback = Some(Err(err));
                        }
                    }
                }
                cx.notify();
            });
        });
        if let Some(panel) = &mut self.subtitle_append
            && panel.id == id
        {
            panel._task = Some(task);
        }
        cx.notify();
    }

    fn toggle_torrent_options(
        &mut self,
        id: TaskId,
        sequential: Option<bool>,
        prioritize_first_last: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        match self.tasks.read(cx).service().set_torrent_options(
            id,
            sequential,
            prioritize_first_last,
        ) {
            Ok(_) => {
                self.torrent_options_error = None;
            }
            Err(error) => {
                self.torrent_options_error = Some((id, crate::i18n::error(&error)));
            }
        }
        cx.notify();
    }

    fn toggle_torrent_files_panel(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if self.torrent_files.as_ref().is_some_and(|p| p.id == id) {
            self.torrent_files = None;
            cx.notify();
            return;
        }
        let handle = self.tasks.read(cx).service().torrent_files(id);
        let task = cx.spawn(async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(files)) => Ok(files),
                Ok(Err(error)) => Err(crate::i18n::error(&error)),
                Err(error) => Err(error.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(panel) = &mut this.torrent_files
                    && panel.id == id
                {
                    if let Ok(files) = &result {
                        panel.wanted = files.iter().filter(|f| f.wanted).map(|f| f.index).collect();
                    }
                    panel.files = Some(result);
                    cx.notify();
                }
            });
        });
        self.torrent_files = Some(TorrentFilesPanel {
            id,
            files: None,
            wanted: Vec::new(),
            applying: false,
            error: None,
            _task: task,
        });
        cx.notify();
    }

    fn toggle_torrent_file(&mut self, id: TaskId, index: i32, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.torrent_files
            && panel.id == id
        {
            if let Some(pos) = panel.wanted.iter().position(|&i| i == index) {
                panel.wanted.remove(pos);
            } else {
                panel.wanted.push(index);
            }
            panel.error = None;
            cx.notify();
        }
    }

    fn select_all_torrent_files(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.torrent_files
            && panel.id == id
            && let Some(Ok(files)) = &panel.files
        {
            panel.wanted = files.iter().map(|f| f.index).collect();
            panel.error = None;
            cx.notify();
        }
    }

    fn apply_torrent_files(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.torrent_files else {
            return;
        };
        if panel.id != id || panel.wanted.is_empty() || panel.applying {
            return;
        }
        let wanted = panel.wanted.clone();
        let wanted_for_player = wanted.clone();
        panel.applying = true;
        panel.error = None;
        let handle = self.tasks.read(cx).service().set_torrent_files(id, wanted);
        panel._task = cx.spawn(async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(error)) => Err(crate::i18n::error(&error)),
                Err(error) => Err(error.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(panel) = &mut this.torrent_files
                    && panel.id == id
                {
                    panel.applying = false;
                    match result {
                        Ok(()) => {
                            this.torrent_files = None;
                            this.player.update(cx, |p, cx| {
                                p.stop_if_torrent_unwanted(id, &wanted_for_player, cx);
                            });
                        }
                        Err(msg) => {
                            panel.error = Some(msg);
                        }
                    }
                    cx.notify();
                }
            });
        });
        cx.notify();
    }

    /// 正在播放当前任务时，在主舞台顶部展示实时联动播控卡片；非播放状态仅在有启动失败或报错提示时显示反馈与回退引导。
    pub(super) fn stream_play_section(&self, row: &Row, cx: &Context<Self>) -> Option<Div> {
        let id = row.task.id;
        let is_done = row.task.status == Status::Done;
        let playing_this = self
            .player
            .read(cx)
            .snapshot()
            .filter(|snap| snap.task_id == Some(id))
            .cloned();
        let startup_failure = self.player.read(cx).startup_failure_for(id).cloned();
        let feedback = self
            .stream_feedback
            .as_ref()
            .filter(|(tid, _)| *tid == id)
            .map(|(_, res)| match res {
                Ok(note) => widgets::note(note.clone(), false).into_any_element(),
                Err(msg) => widgets::error_text(msg.clone()).into_any_element(),
            });

        let Some(snap) = playing_this else {
            if let Some(report) = startup_failure {
                let message =
                    crate::player::format_startup_failure(&report.failure, crate::i18n::current());
                let local_file = is_done
                    .then(|| {
                        row.present
                            .as_ref()
                            .filter(|p| p.playable)
                            .and_then(|p| p.playable_path.clone())
                    })
                    .flatten();
                let mut actions = div().flex().flex_wrap().items_center().gap(px(8.));
                let has_external = report.fallback_external.is_some();
                if let Some(ext) = report.fallback_external {
                    let ext_name = ext.name;
                    actions = actions.child(
                        Button::new(
                            "player-fallback-external",
                            tr_format!(
                                "改用 {ext_name} 打开",
                                "改用 {ext_name} 開啟",
                                "Open in {ext_name}"
                            ),
                            Kind::Primary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.player.update(cx, |p, cx| p.clear_startup_failure(cx));
                            this.play_task_external(id, is_done, ext.clone(), cx);
                        })),
                    );
                }
                if let Some(path) = local_file {
                    actions = actions.child(
                        Button::new(
                            "player-fallback-system",
                            tr!(
                                "用系统播放器打开",
                                "用系統播放器開啟",
                                "Open in system player"
                            ),
                            if has_external {
                                Kind::Secondary
                            } else {
                                Kind::Primary
                            },
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.player.update(cx, |p, cx| p.clear_startup_failure(cx));
                            this.play_media_file(path.clone(), cx);
                        })),
                    );
                }
                actions = actions
                    .child(
                        Button::new(
                            "player-fallback-settings",
                            tr!("切换默认播放器", "切換預設播放器", "Player settings"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.player.update(cx, |p, cx| p.clear_startup_failure(cx));
                            this.open_settings_at(crate::settings::Section::Download, window, cx);
                        })),
                    )
                    .child(
                        Button::new(
                            "player-fallback-dismiss",
                            tr!("关闭", "關閉", "Dismiss"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.player.update(cx, |p, cx| p.clear_startup_failure(cx));
                        })),
                    );
                let card = div()
                    .w_full()
                    .px(px(14.))
                    .py(px(12.))
                    .rounded(px(CONTROL_RADIUS))
                    .bg(theme::alpha(theme::warn(), 0.1))
                    .border_1()
                    .border_color(theme::alpha(theme::warn(), 0.35))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::warn())
                            .child(if report.failure.after_connect {
                                tr!(
                                    "内置播放器意外退出",
                                    "內建播放器意外結束",
                                    "Built-in player closed unexpectedly"
                                )
                            } else {
                                tr!(
                                    "内置播放器启动失败",
                                    "內建播放器啟動失敗",
                                    "Built-in player failed to start"
                                )
                            }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(12.5))
                            .line_height(px(18.))
                            .text_color(theme::ink_2())
                            .child(message),
                    )
                    .child(actions);
                return Some(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(card)
                        .children(feedback),
                );
            }
            return feedback.map(|fb| div().w_full().child(fb));
        };
        let status_label = if snap.buffering && !snap.paused {
            tr!("正在缓冲", "正在緩衝", "Buffering")
        } else if snap.paused {
            tr!("已暂停", "已暫停", "Paused")
        } else {
            tr!("正在播放", "正在播放", "Playing")
        };
        let time_text = match (snap.position_secs, snap.duration_secs) {
            (Some(pos), Some(dur)) if dur > 0.0 => {
                format!("{} / {}", format_player_secs(pos), format_player_secs(dur))
            }
            (Some(pos), _) => format_player_secs(pos),
            _ => "00:00".to_owned(),
        };
        let pause_label = if snap.paused {
            tr!("继续", "繼續", "Resume")
        } else {
            tr!("暂停", "暫停", "Pause")
        };
        let ontop_label = if snap.ontop {
            tr!("取消置顶", "取消置頂", "Unpin")
        } else {
            tr!("置顶小窗", "置頂小窗", "Pin on top")
        };
        let card = widgets::lit(
            div()
                .w_full()
                .px(px(14.))
                .py(px(12.))
                .rounded(px(CONTROL_RADIUS))
                .flex()
                .flex_col()
                .gap(px(10.)),
            Toward::Left,
            theme::accent(),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .w(px(7.))
                                .h(px(7.))
                                .rounded(px(4.))
                                .bg(if snap.paused {
                                    theme::ink_3()
                                } else {
                                    theme::accent()
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::ink())
                                .child(status_label),
                        )
                        .when(snap.ontop, |el| {
                            el.child(
                                div()
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(5.))
                                    .bg(theme::alpha(theme::accent(), 0.16))
                                    .text_size(px(11.))
                                    .text_color(theme::accent())
                                    .child(tr!("置顶", "置頂", "Pinned")),
                            )
                        }),
                )
                .child(
                    div()
                        .font_family(widgets::MONO)
                        .text_size(px(12.5))
                        .text_color(theme::ink_2())
                        .child(time_text),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(
                    Button::new(
                        "stream-focus",
                        tr!("聚焦播放窗", "聚焦播放視窗", "Focus player"),
                        Kind::Primary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.player.update(cx, |p, _| p.focus_window());
                    })),
                )
                .child(
                    Button::new("stream-pause", pause_label, Kind::Secondary)
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.player.update(cx, |p, _| p.toggle_pause());
                        })),
                )
                .child(
                    Button::new("stream-ontop", ontop_label, Kind::Secondary)
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.player.update(cx, |p, _| p.toggle_ontop());
                        })),
                )
                .child(
                    Button::new(
                        "stream-stop",
                        tr!("停止播放", "停止播放", "Stop"),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.player.update(cx, |p, cx| p.stop(cx));
                    })),
                )
                .when(snap.uses_stream_token, |bar| {
                    bar.child(
                        Button::new(
                            "stream-copy",
                            tr!("复制本机流地址", "複製本機串流位址", "Copy stream URL"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_stream_url(id, false, cx);
                        })),
                    )
                }),
        );
        let caption_label = if row.task.status == Status::Done {
            tr!("正在播放", "正在播放", "Now playing")
        } else {
            tr!("边下边播", "邊下邊播", "Stream while downloading")
        };
        Some(
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(8.))
                .child(widgets::caption(caption_label))
                .child(card)
                .children(feedback),
        )
    }

    /// 渲染底栏统一的「边下边播 ▾」（下载中/暂停中）或「播放 ▾」（已完成）分体下拉按钮。
    pub(super) fn render_play_split_button(
        &self,
        row: &Row,
        is_done: bool,
        primary: bool,
        large: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = row.task.id;
        let playing_this = self.player.read(cx).is_playing(id);
        let menu_open = self
            .play_menu
            .as_ref()
            .is_some_and(|(tid, _, _)| *tid == id);
        let label = if playing_this {
            tr!("聚焦播放窗", "聚焦播放視窗", "Focus player")
        } else if is_done {
            tr!("播放", "播放", "Play")
        } else {
            tr!("边下边播", "邊下邊播", "Stream now")
        };
        let (height, pad_l, pad_r, caret_w, text_size) = if large {
            (48., 22., 16., 38., 15.)
        } else {
            (36., 15., 12., 30., 13.)
        };
        let accent = theme::accent();
        let main_bg = if primary { accent } else { theme::wash() };
        let main_hover = if primary {
            theme::alpha(accent, 0.86)
        } else {
            theme::hover()
        };
        let fg = if primary { theme::on() } else { theme::ink() };
        let divider = if primary {
            theme::alpha(theme::on(), 0.24)
        } else {
            theme::outline()
        };

        let left_part = div()
            .id(("play-split-main", id.0 as u64))
            .h_full()
            .pl(px(pad_l))
            .pr(px(pad_r))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_size(px(text_size))
            .font_weight(if primary {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .text_color(fg)
            .whitespace_nowrap()
            .hover(move |s| s.bg(main_hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.more = None;
                this.play_menu = None;
                this.media_process_menu = None;
                if this.player.read(cx).is_playing(id) {
                    this.player.update(cx, |p, _| p.focus_window());
                } else {
                    this.play_task_default(id, is_done, cx);
                }
                cx.notify();
            }))
            .child(label);

        let right_part = div()
            .id(("play-split-caret", id.0 as u64))
            .h_full()
            .w(px(caret_w))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_size(px(11.))
            .text_color(fg)
            .hover(move |s| s.bg(main_hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.more = None;
                this.media_process_menu = None;
                if this
                    .play_menu
                    .as_ref()
                    .is_some_and(|(tid, _, _)| *tid == id)
                {
                    this.play_menu = None;
                } else {
                    let externals = crate::player::locate::detect_external_players();
                    this.play_menu = Some((id, is_done, externals));
                }
                cx.notify();
            }))
            .child(if menu_open { "▴" } else { "▾" });

        let mut split = div()
            .h(px(height))
            .rounded(px(CONTROL_RADIUS))
            .overflow_hidden()
            .flex()
            .flex_none()
            .items_center()
            .bg(main_bg)
            .when(!primary, |el| el.border_1().border_color(theme::outline()))
            .child(left_part)
            .child(div().w(px(1.)).h(px(height * 0.52)).bg(divider))
            .child(right_part);
        if menu_open && !primary {
            split = split.border_color(theme::alpha(accent, 0.55));
        }

        div()
            .relative()
            .child(split)
            .child(widgets::anchor_probe(&self.anchors, "stage-play-split"))
            .into_any_element()
    }

    /// 渲染挂载在窗口根浮层的「边下边播 / 播放」向上翻转菜单（不被舞台下半部容器或窗口底边裁切）。
    pub(super) fn render_play_floating_menu(
        &self,
        id: TaskId,
        is_done: bool,
        externals: Vec<crate::player::locate::ExternalPlayer>,
        placement: widgets::DropdownPlacement,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let tasks = self.tasks.read(cx);
        let row = tasks.row(id)?;
        let default_mode = tasks.settings().stream_player;
        let local_path = is_done
            .then(|| {
                row.present
                    .as_ref()
                    .filter(|p| p.playable)
                    .and_then(|p| p.playable_path.clone())
            })
            .flatten();
        let supports_stream_url = supports_stream_service(row);

        let mut items: Vec<AnyElement> = Vec::new();
        let mut builtin_btn = Button::new(
            "play-menu-builtin",
            tr!("内置播放器", "內建播放器", "Built-in player"),
            Kind::Text,
        )
        .w_full()
        .justify_start();
        if default_mode == solen_app::StreamPlayerMode::BuiltIn {
            builtin_btn = builtin_btn.detail(tr!("默认", "預設", "Default"));
        }
        items.push(
            builtin_btn
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.play_menu = None;
                    this.play_task_builtin(id, is_done, cx);
                }))
                .into_any_element(),
        );

        for (idx, ext) in externals.into_iter().enumerate() {
            let ext_name = ext.name;
            let ext_clone = ext.clone();
            let mut btn = Button::new(
                ("play-menu-ext", idx as u64),
                tr_format!(
                    "用 {ext_name} 打开",
                    "用 {ext_name} 開啟",
                    "Open in {ext_name}"
                ),
                Kind::Text,
            )
            .w_full()
            .justify_start();
            if idx == 0 && default_mode == solen_app::StreamPlayerMode::External {
                btn = btn.detail(tr!("默认", "預設", "Default"));
            }
            items.push(
                btn.on_click(cx.listener(move |this, _, _, cx| {
                    this.play_menu = None;
                    this.play_task_external(id, is_done, ext_clone.clone(), cx);
                }))
                .into_any_element(),
            );
        }

        if let Some(path) = local_path {
            items.push(
                Button::new(
                    "play-menu-system",
                    tr!("系统默认播放器", "系統預設播放器", "System default player"),
                    Kind::Text,
                )
                .w_full()
                .justify_start()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.play_menu = None;
                    this.play_media_file(path.clone(), cx);
                }))
                .into_any_element(),
            );
        }

        if supports_stream_url {
            items.push(
                div()
                    .w_full()
                    .h(px(1.))
                    .my(px(4.))
                    .bg(theme::rule())
                    .into_any_element(),
            );
            items.push(
                Button::new(
                    "play-menu-copy-url",
                    tr!("复制本机流地址", "複製本機串流位址", "Copy stream URL"),
                    Kind::Text,
                )
                .w_full()
                .justify_start()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.play_menu = None;
                    this.open_stream_url(id, false, cx);
                }))
                .into_any_element(),
            );
        }

        let inner_max_h = (placement.max_height - 14.0).max(96.0);
        Some(
            widgets::apply_dropdown_placement(
                div()
                    .id("play-split-menu")
                    .occlude()
                    .p(px(6.))
                    .rounded(px(widgets::CONTAINER_RADIUS))
                    .bg(theme::bg())
                    .border_1()
                    .border_color(theme::outline())
                    .shadow_lg()
                    .child(
                        div()
                            .w_full()
                            .max_h(px(inner_max_h))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(items)
                            .overflow_y_scrollbar()
                            .id("play-split-menu-scroll"),
                    ),
                placement,
            )
            .into_any_element(),
        )
    }

    /// 渲染已完成音视频任务底栏的 `[媒体处理 | ▾]` 拆分按钮：
    /// 左侧主部载入全宽「媒体处理」工作台时间线，右侧 `▾` 弹出全部已保存流水线预设一键入队。
    pub(super) fn render_media_process_split_button(
        &self,
        row: &Row,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = row.task.id;
        let menu_open = self.media_process_menu == Some(id);
        let path_for_main = row
            .present
            .as_ref()
            .and_then(|p| p.playable_path.clone().or_else(|| p.shown.clone()))
            .or_else(|| {
                crate::tasks::main_output(&row.task.spec).map(std::path::Path::to_path_buf)
            });
        let height = 36.;

        let left_part = div()
            .id(("media-proc-split-main", id.0 as u64))
            .h_full()
            .pl(px(14.))
            .pr(px(11.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_size(px(13.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::ink())
            .whitespace_nowrap()
            .hover(|s| s.bg(theme::hover()))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.more = None;
                this.play_menu = None;
                this.media_process_menu = None;
                this.open_toolbox_for_task(Some(id), path_for_main.clone(), window, cx);
            }))
            .child(tr!("媒体处理", "媒體處理", "Media"));

        let right_part = div()
            .id(("media-proc-split-caret", id.0 as u64))
            .h_full()
            .w(px(30.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_size(px(11.))
            .text_color(theme::ink_2())
            .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.more = None;
                this.play_menu = None;
                this.media_process_menu = if this.media_process_menu == Some(id) {
                    None
                } else {
                    Some(id)
                };
                cx.notify();
            }))
            .child(if menu_open { "▴" } else { "▾" });

        let split = div()
            .h(px(height))
            .rounded(px(CONTROL_RADIUS))
            .overflow_hidden()
            .flex()
            .flex_none()
            .items_center()
            .bg(theme::wash())
            .border_1()
            .border_color(if menu_open {
                theme::alpha(theme::accent(), 0.55)
            } else {
                theme::outline()
            })
            .child(left_part)
            .child(div().w(px(1.)).h(px(height * 0.52)).bg(theme::outline()))
            .child(right_part);

        div()
            .relative()
            .child(split)
            .child(widgets::anchor_probe(
                &self.anchors,
                "stage-media-proc-split",
            ))
            .into_any_element()
    }

    /// 渲染挂载在窗口根浮层的已完成任务 `[媒体处理 | ▾]` 快速套用预设浮层（贴底触发器自动向上翻转展开，零底边裁切）。
    pub(super) fn render_media_process_floating_menu(
        &self,
        id: TaskId,
        placement: widgets::DropdownPlacement,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let tasks = self.tasks.read(cx);
        let row = tasks.row(id)?;
        let target_path = row
            .present
            .as_ref()
            .and_then(|p| p.playable_path.clone().or_else(|| p.shown.clone()))
            .or_else(|| {
                crate::tasks::main_output(&row.task.spec).map(std::path::Path::to_path_buf)
            });
        let path_for_custom = target_path.clone();
        let presets = tasks.pipeline_presets().to_vec();

        let mut items: Vec<AnyElement> = presets
            .iter()
            .enumerate()
            .map(|(idx, preset)| {
                let preset_id = preset.id.clone();
                let preset_name = crate::toolbox::display_preset_name(preset);
                let path_for_enqueue = target_path.clone();
                let steps_n = preset.steps.iter().filter(|s| s.enabled).count();
                Button::new(
                    ("media-proc-preset", idx as u64),
                    preset_name.clone(),
                    Kind::Text,
                )
                .detail(tr_format!(
                    "{steps_n} 步",
                    "{steps_n} 步",
                    "{steps_n} steps"
                ))
                .w_full()
                .justify_start()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.media_process_menu = None;
                    let req = solen_app::NewPipelineJobRequest {
                        source_task_id: Some(id),
                        source_path: path_for_enqueue.clone(),
                        preset_id: Some(preset_id.clone()),
                        preset_name: Some(preset_name.clone()),
                        steps: None,
                        output_dir: None,
                        conflict: solen_app::toolbox::ConflictPolicy::AutoNumber,
                    };
                    let _ = this
                        .tasks
                        .update(cx, |tasks, cx| tasks.enqueue_postprocess(req, cx));
                    cx.notify();
                }))
                .into_any_element()
            })
            .collect();

        items.push(
            div()
                .my(px(3.))
                .h(px(1.))
                .w_full()
                .bg(theme::rule())
                .into_any_element(),
        );
        items.push(
            Button::new(
                "media-proc-open-workbench",
                tr!(
                    "在媒体处理工作台自定义…",
                    "在媒體處理工作台自訂…",
                    "Customize in Media Processing…"
                ),
                Kind::Text,
            )
            .w_full()
            .justify_start()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.media_process_menu = None;
                this.open_toolbox_for_task(Some(id), path_for_custom.clone(), window, cx);
            }))
            .into_any_element(),
        );

        let inner_max_h = (placement.max_height - 14.0).max(120.0);
        Some(
            widgets::apply_dropdown_placement(
                div()
                    .id("media-proc-split-menu")
                    .occlude()
                    .p(px(6.))
                    .rounded(px(widgets::CONTAINER_RADIUS))
                    .bg(theme::moon())
                    .border_1()
                    .border_color(theme::outline())
                    .shadow_lg()
                    .child(
                        div()
                            .w_full()
                            .max_h(px(inner_max_h))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(items)
                            .overflow_y_scrollbar()
                            .id("media-proc-split-menu-scroll"),
                    ),
                placement,
            )
            .into_any_element(),
        )
    }

    /// 舞台内容区的后处理联动模块：
    /// - 下载中 / 排队中 / 暂停中任务：展示当前绑定的「下载后处理」策略，可随时切换；
    /// - 已完成任务：若有后台关联的 `PipelineJob`，展示独立进度、停止、成品定位或零网络流量重试。
    fn postprocess_stage_section(&self, row: &Row, cx: &Context<Self>) -> Option<Div> {
        let id = row.task.id;
        let tasks = self.tasks.read(cx);
        if matches!(
            row.task.status,
            Status::Running | Status::Queued | Status::Paused
        ) {
            let binding = tasks.task_postprocess_binding(id);
            let label = super::popovers::binding_short_label(&binding, tasks.pipeline_presets());
            let explicit = matches!(
                binding,
                solen_app::TaskPostprocessBinding::Preset { .. }
                    | solen_app::TaskPostprocessBinding::Steps { .. }
            );
            return Some(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(CONTROL_RADIUS))
                    .border_1()
                    .border_color(if explicit {
                        theme::alpha(theme::accent(), 0.42)
                    } else {
                        theme::rule()
                    })
                    .bg(theme::wash())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(12.))
                            .child(div().text_color(theme::ink_3()).child(tr!(
                                "下载后处理",
                                "下載後處理",
                                "Post-processing"
                            )))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if explicit {
                                        theme::accent()
                                    } else {
                                        theme::ink_2()
                                    })
                                    .child(label),
                            ),
                    )
                    .child(
                        div()
                            .relative()
                            .child(
                                Button::new(
                                    ("stage-pp-change", id.0 as u64),
                                    tr!("更改 ▾", "變更 ▾", "Change ▾"),
                                    Kind::Text,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.toggle_popover(
                                            super::Popover::TaskPostprocess(id),
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(widgets::anchor_probe(&self.anchors, "task-postprocess")),
                    ),
            );
        }

        if row.task.status != Status::Done {
            return None;
        }
        let job = tasks.latest_postprocess_job_for_task(id)?.clone();
        let job_id = job.id;
        let pct = f32::from(job.progress_permille.min(1000)) / 10.0;
        let (badge, tone) = match job.status {
            solen_app::PipelineJobStatus::Queued => (
                tr!("后处理排队中", "後處理排隊中", "Post-process queued"),
                theme::ink_2(),
            ),
            solen_app::PipelineJobStatus::Running => (
                tr!(
                    "后台媒体处理中",
                    "背景媒體處理中",
                    "Processing in background"
                ),
                theme::proc(),
            ),
            solen_app::PipelineJobStatus::Done => (
                tr!(
                    "后处理成品已生成",
                    "後處理成品已產生",
                    "Processed output ready"
                ),
                theme::accent(),
            ),
            solen_app::PipelineJobStatus::Failed => (
                tr!(
                    "后处理失败（原文件完好）",
                    "後處理失敗（原檔案完好）",
                    "Post-process failed (source intact)"
                ),
                theme::danger(),
            ),
            solen_app::PipelineJobStatus::Cancelled => (
                tr!(
                    "后处理已停止（原文件完好）",
                    "後處理已停止（原檔案完好）",
                    "Post-process stopped (source intact)"
                ),
                theme::warn(),
            ),
        };
        let shown_preset =
            crate::toolbox::display_preset_name_by_id(job.preset_id.as_deref(), &job.preset_name);
        let detail_line = match job.status {
            solen_app::PipelineJobStatus::Queued | solen_app::PipelineJobStatus::Running => {
                let idx = (job.current_step_index + 1).min(job.total_steps.max(1));
                let step_label = if job.current_step_label.is_empty() {
                    shown_preset.clone()
                } else {
                    job.current_step_label.clone()
                };
                tr_format!(
                    "{} · 第 {idx}/{} 步（{step_label}）· {pct:.0}% · 原视频可直接播放",
                    "{} · 第 {idx}/{} 步（{step_label}）· {pct:.0}% · 原影片可直接播放",
                    "{} · Step {idx}/{} ({step_label}) · {pct:.0}% · Original ready to play",
                    shown_preset,
                    job.total_steps.max(1)
                )
            }
            solen_app::PipelineJobStatus::Done => job
                .output_path
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .map(|name| format!("{shown_preset} → {name}"))
                .unwrap_or(shown_preset),
            solen_app::PipelineJobStatus::Failed => job.error.clone().unwrap_or_else(|| {
                tr!("本地处理步骤失败", "本機處理步驟失敗", "Local step failed").to_owned()
            }),
            solen_app::PipelineJobStatus::Cancelled => shown_preset,
        };
        let output_path = job.output_path.clone();

        Some(
            div()
                .p(px(12.))
                .rounded(px(CONTROL_RADIUS))
                .border_1()
                .border_color(theme::alpha(tone, 0.42))
                .bg(theme::alpha(tone, 0.08))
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
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(tone)
                                        .child(badge),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(11.5))
                                        .text_color(theme::ink_2())
                                        .child(detail_line),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(px(6.))
                                .when(job.status.is_active(), |row| {
                                    row.child(
                                        Button::new(
                                            ("stage-pp-stop", job_id.0 as u64),
                                            tr!("停止", "停止", "Stop"),
                                            Kind::Secondary,
                                        )
                                        .size(Size::Small)
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.tasks.update(cx, |t, cx| {
                                                    t.cancel_postprocess(job_id, cx)
                                                });
                                            }),
                                        ),
                                    )
                                })
                                .when(
                                    matches!(
                                        job.status,
                                        solen_app::PipelineJobStatus::Failed
                                            | solen_app::PipelineJobStatus::Cancelled
                                    ),
                                    |row| {
                                        row.child(
                                            Button::new(
                                                ("stage-pp-retry", job_id.0 as u64),
                                                tr!("本地重试", "本機重試", "Retry locally"),
                                                Kind::Warn,
                                            )
                                            .size(Size::Small)
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.tasks.update(cx, |t, cx| {
                                                        t.retry_postprocess(job_id, cx)
                                                    });
                                                }),
                                            ),
                                        )
                                    },
                                )
                                .when_some(
                                    (job.status == solen_app::PipelineJobStatus::Done)
                                        .then_some(output_path)
                                        .flatten(),
                                    |row, path| {
                                        row.child(
                                            Button::new(
                                                ("stage-pp-reveal", job_id.0 as u64),
                                                if cfg!(target_os = "macos") {
                                                    tr!(
                                                        "在访达中显示成品",
                                                        "在 Finder 中顯示成品",
                                                        "Reveal output"
                                                    )
                                                } else {
                                                    tr!("显示成品", "顯示成品", "Reveal output")
                                                },
                                                Kind::Secondary,
                                            )
                                            .size(Size::Small)
                                            .on_click(
                                                move |_, _, cx| {
                                                    cx.reveal_path(&path);
                                                },
                                            ),
                                        )
                                    },
                                ),
                        ),
                )
                .when(job.status.is_active(), |card| {
                    let ratio =
                        (f32::from(job.progress_permille.min(1000)) / 1000.0).clamp(0.02, 1.0);
                    card.child(
                        div()
                            .h(px(3.))
                            .w_full()
                            .rounded_full()
                            .bg(theme::alpha(theme::ink(), 0.1))
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui_kit::relative(ratio))
                                    .rounded_full()
                                    .bg(tone),
                            ),
                    )
                }),
        )
    }

    pub(super) fn play_task_default(&mut self, id: TaskId, is_done: bool, cx: &mut Context<Self>) {
        let mode = self.tasks.read(cx).settings().stream_player;
        match mode {
            solen_app::StreamPlayerMode::BuiltIn => self.play_task_builtin(id, is_done, cx),
            solen_app::StreamPlayerMode::External => {
                if let Some(ext) = crate::player::locate::detect_external_player() {
                    self.play_task_external(id, is_done, ext, cx);
                } else if is_done
                    && let Some(path) = self
                        .tasks
                        .read(cx)
                        .row(id)
                        .and_then(|r| r.present.as_ref())
                        .filter(|p| p.playable)
                        .and_then(|p| p.playable_path.clone())
                {
                    self.play_media_file(path, cx);
                } else {
                    self.open_stream_url(id, true, cx);
                }
            }
        }
    }

    fn play_task_builtin(&mut self, id: TaskId, is_done: bool, cx: &mut Context<Self>) {
        let (title, is_hls_running, local_fallback, relocated) = {
            let tasks = self.tasks.read(cx);
            let Some(row) = tasks.row(id) else {
                return;
            };
            let title = if !row.task.spec.title.trim().is_empty() {
                row.task.spec.title.clone()
            } else {
                row.file_name.clone()
            };
            let is_hls_running = row.task.spec.hls().is_some() && row.task.status != Status::Done;
            let local_fallback = is_done
                .then(|| {
                    row.present
                        .as_ref()
                        .filter(|p| p.playable)
                        .and_then(|p| p.playable_path.clone())
                })
                .flatten();
            let relocated = is_done
                && row
                    .present
                    .as_ref()
                    .and_then(|p| p.shown.as_deref())
                    .is_some_and(|shown| Some(shown) != crate::tasks::main_output(&row.task.spec));
            (title, is_hls_running, local_fallback, relocated)
        };
        let (stream_url, file_index, is_dynamic_hls, uses_stream_token) = if relocated
            && let Some(path) = local_fallback.as_ref().filter(|p| p.exists())
        {
            (path.to_string_lossy().into_owned(), None, false, false)
        } else {
            let stream_res = self.tasks.read(cx).service().stream_url(id, None);
            match stream_res {
                Ok(target) => {
                    let dyn_hls = is_hls_running && target.mime == "application/vnd.apple.mpegurl";
                    (target.url, target.file_index, dyn_hls, true)
                }
                Err(err) => {
                    if let Some(path) = local_fallback
                        && path.exists()
                    {
                        (path.to_string_lossy().into_owned(), None, false, false)
                    } else {
                        self.stream_feedback = Some((id, Err(crate::i18n::error(&err))));
                        cx.notify();
                        return;
                    }
                }
            }
        };
        let req = crate::player::PlayRequest {
            task_id: id,
            file_index,
            title,
            stream_url,
            mode: solen_app::StreamPlayerMode::BuiltIn,
            override_external: None,
            is_dynamic_hls,
            uses_stream_token,
            theme: theme::current(),
            language: crate::i18n::current(),
        };
        self.pending_stream_watch_seq = self.pending_stream_watch_seq.wrapping_add(1);
        match self.player.update(cx, |p, cx| p.play_stream(req, cx)) {
            Ok(_) => self.stream_feedback = None,
            Err(err) => self.stream_feedback = Some((id, Err(err))),
        }
        cx.notify();
    }

    fn play_task_external(
        &mut self,
        id: TaskId,
        is_done: bool,
        external: crate::player::locate::ExternalPlayer,
        cx: &mut Context<Self>,
    ) {
        let local_path = is_done
            .then(|| {
                self.tasks
                    .read(cx)
                    .row(id)
                    .and_then(|r| r.present.as_ref())
                    .filter(|p| p.playable)
                    .and_then(|p| p.playable_path.clone())
            })
            .flatten()
            .filter(|p| p.exists());
        let target_arg = if let Some(path) = local_path {
            path.to_string_lossy().into_owned()
        } else {
            match self.tasks.read(cx).service().stream_url(id, None) {
                Ok(t) => t.url,
                Err(error) => {
                    self.stream_feedback = Some((id, Err(crate::i18n::error(&error))));
                    cx.notify();
                    return;
                }
            }
        };
        let ext_name = external.name;
        match crate::player::locate::launch_external(&external, &target_arg) {
            Ok(()) => {
                self.stream_feedback = None;
                self.tell(
                    tr_format!(
                        "已通过 {ext_name} 打开播放",
                        "已透過 {ext_name} 開啟播放",
                        "Opened in {ext_name}"
                    ),
                    cx,
                );
            }
            Err(err) => {
                self.stream_feedback = Some((id, Err(err)));
            }
        }
        cx.notify();
    }

    fn open_stream_url(&mut self, id: TaskId, launch_player: bool, cx: &mut Context<Self>) {
        match self.tasks.read(cx).service().stream_url(id, None) {
            Ok(target) => {
                if !launch_player {
                    crate::clipboard::write_text(target.url.clone(), cx);
                    self.stream_feedback = None;
                    self.tell(
                        tr!(
                            "已复制本机流地址",
                            "已複製本機串流位址",
                            "Local stream URL copied"
                        )
                        .to_owned(),
                        cx,
                    );
                } else {
                    let (mode, title, is_hls_running) = {
                        let tasks = self.tasks.read(cx);
                        let mode = tasks.settings().stream_player;
                        let row = tasks.row(id);
                        let title = row
                            .map(|r| r.task.spec.title.clone())
                            .filter(|t| !t.trim().is_empty())
                            .unwrap_or_else(|| target.filename.clone());
                        let is_hls_running = row.is_some_and(|r| {
                            r.task.spec.hls().is_some() && r.task.status != Status::Done
                        });
                        (mode, title, is_hls_running)
                    };
                    let req = crate::player::PlayRequest {
                        task_id: id,
                        file_index: target.file_index,
                        title,
                        stream_url: target.url,
                        mode,
                        override_external: None,
                        is_dynamic_hls: is_hls_running
                            && target.mime == "application/vnd.apple.mpegurl",
                        uses_stream_token: true,
                        theme: theme::current(),
                        language: crate::i18n::current(),
                    };
                    self.pending_stream_watch_seq = self.pending_stream_watch_seq.wrapping_add(1);
                    match self.player.update(cx, |p, cx| p.play_stream(req, cx)) {
                        Ok(Some(external_name)) => {
                            self.stream_feedback = None;
                            self.tell(
                                tr_format!(
                                    "已通过 {external_name} 打开播放",
                                    "已透過 {external_name} 開啟播放",
                                    "Opened in {external_name}"
                                ),
                                cx,
                            );
                        }
                        Ok(None) => {
                            self.stream_feedback = None;
                        }
                        Err(err) => {
                            self.stream_feedback = Some((id, Err(err)));
                        }
                    }
                }
            }
            Err(error) => {
                self.stream_feedback = Some((id, Err(crate::i18n::error(&error))));
            }
        }
        cx.notify();
    }

    /// 在下或做种的 BT 任务的诊断一节：按 `Bad → Warn → Ok` 置顶异常项，并附带冷却的手动「刷新节点」按钮。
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
        let remaining = self.reannounce_cooldown_secs(id);
        let reannounce_label: String = match remaining {
            Some(secs) => tr_format!(
                "刷新节点 ({secs}s)",
                "重新整理節點 ({secs}s)",
                "Refresh peers ({secs}s)"
            ),
            None => tr!("刷新节点", "重新整理節點", "Refresh peers").to_owned(),
        };
        let reannounce_btn = || {
            Button::new("reannounce", reannounce_label.clone(), Kind::Secondary)
                .size(Size::Small)
                .disabled(remaining.is_some())
                .on_click(cx.listener(move |this, _, _, cx| this.reannounce(id, cx)))
        };
        let actions = |label: &'static str| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(button(label))
                .child(reannounce_btn())
        };
        let reannounce_err = self
            .reannounce_error
            .as_ref()
            .filter(|(tid, _)| *tid == id)
            .map(|(_, msg)| widgets::error_text(msg.clone()));
        let body: AnyElement = match shown.map(|diagnosis| &diagnosis.result) {
            None => actions(tr!(
                "诊断网络与节点",
                "診斷網路與節點",
                "Check network and peers"
            ))
            .into_any_element(),
            Some(None) => div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(8.))
                .child(widgets::note(
                    tr!("正在诊断…", "正在診斷…", "Checking…"),
                    false,
                ))
                .child(reannounce_btn())
                .into_any_element(),
            Some(Some(Err(reason))) => div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(8.))
                .child(widgets::error_text(reason.clone()))
                .child(actions(tr!("重新诊断", "重新診斷", "Check again")))
                .into_any_element(),
            Some(Some(Ok(checks))) => div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(8.))
                .children(checks.iter().map(|check| {
                    widgets::check_line(check.level, check.text.get(crate::i18n::current()))
                        .into_any_element()
                }))
                .child(actions(tr!("重新诊断", "重新診斷", "Check again")))
                .into_any_element(),
        };
        Some(
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(8.))
                .child(widgets::caption(tr!("诊断", "診斷", "Diagnostics")))
                .child(body)
                .children(reannounce_err),
        )
    }

    /// 手动刷新节点冷却时长（秒）。
    fn reannounce_cooldown_secs(&self, id: TaskId) -> Option<u64> {
        const COOLDOWN: std::time::Duration = std::time::Duration::from_secs(15);
        let at = *self.reannounce_at.get(&id)?;
        let elapsed = at.elapsed();
        if elapsed >= COOLDOWN {
            None
        } else {
            Some(
                (COOLDOWN - elapsed)
                    .saturating_sub(std::time::Duration::from_nanos(1))
                    .as_secs()
                    + 1,
            )
        }
    }

    /// 手动触发 BT 任务 `id` 刷新节点，并启动 15 秒界面冷却倒计时。
    fn reannounce(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if self.reannounce_cooldown_secs(id).is_some() {
            return;
        }
        match self.tasks.read(cx).service().reannounce_torrent(id) {
            Ok(()) => {
                self.reannounce_at.insert(id, std::time::Instant::now());
                self.reannounce_error = None;
                self._reannounce_tick = Some(cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor()
                            .timer(std::time::Duration::from_secs(1))
                            .await;
                        let keep = this.update(cx, |this, cx| {
                            this.reannounce_at
                                .retain(|_, at| at.elapsed() < std::time::Duration::from_secs(15));
                            cx.notify();
                            !this.reannounce_at.is_empty()
                        });
                        if !matches!(keep, Ok(true)) {
                            break;
                        }
                    }
                }));
            }
            Err(error) => {
                self.reannounce_error = Some((id, crate::i18n::error(&error)));
            }
        }
        cx.notify();
    }

    /// 诊断 BT 任务 `id`（这时的运行为 `run`），结果写进诊断一节；之前的结果作废。
    fn diagnose(&mut self, id: TaskId, run: (u64, bool), cx: &mut Context<Self>) {
        let handle = self.tasks.read(cx).service().diagnose(id);
        let running = cx.spawn(async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(checks)) => Ok(checks),
                Ok(Err(error)) => Err(crate::i18n::error(&error)),
                Err(join) => Err(tr_format!(
                    "诊断时出错：{join}",
                    "診斷時出錯：{join}",
                    "Diagnostics failed. {join}"
                )),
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

/// 云离线的文件，一行一个；多时只露出 [`CLOUD_FILES_SHOWN`] 行、在里面滚动（位置在 `scroll`）。
fn cloud_files(files: Vec<FileLine>, scroll: &UniformListScrollHandle) -> impl IntoElement {
    let files = Rc::new(files);
    let count = files.len();
    let height = count.min(CLOUD_FILES_SHOWN) as f32 * CLOUD_FILE_HEIGHT;
    let rows = uniform_list("cloud-files", count, move |range, _, _| {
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
                            .w(px(160.))
                            .text_color(state)
                            .child(file.state.clone()),
                    )
            })
            .collect()
    })
    .track_scroll(scroll)
    .size_full();
    div()
        .relative()
        .h(px(height))
        .flex_none()
        .child(rows)
        .vertical_scrollbar(scroll)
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
        tr!("保存", "儲存", "Save").to_owned()
    } else if row.task.spec.pending().is_some() {
        tr!("保存并重新检测", "儲存並重新檢測", "Save and recheck").to_owned()
    } else {
        let failed = matches!(row.task.status, Status::Failed(_));
        tr_format!(
            "保存并{}",
            "儲存並{}",
            "Save and {}",
            resume_label(failed, row.task.write_only)
        )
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

/// 标题块：任务名（20 号，最多两行，单栏时一行）与下面一行来源与种类。
fn title(row: &Row, layout: Layout, shifted_for_batch_back: bool) -> Div {
    let spec = &row.task.spec;
    let kind = match &spec.kind {
        solen_app::Kind::Pending(_) => None,
        solen_app::Kind::Hls(_) => Some(format::stream_kind(&spec.url).label()),
        solen_app::Kind::FlvLive(_) => Some("HTTP-FLV"),
        solen_app::Kind::File(_) => Some(tr!("文件", "檔案", "File")),
        solen_app::Kind::Torrent(_) => Some("BT"),
        solen_app::Kind::Cloud(_) => Some(tr!(
            "PikPak 云离线",
            "PikPak 雲離線",
            "PikPak cloud download"
        )),
        solen_app::Kind::Web(_) => Some(tr!("网页视频", "網頁影片", "Web video")),
    };
    let source = format::task_source(spec);
    let subtitle = if row.task.status == Status::Done {
        let label = tr!("来源", "來源", "Source");
        match spec.web().filter(|web| !web.page_tracks()) {
            Some(web) => {
                let plugin = &web.plugin;
                tr_format!(
                    "{label}  {source} · 插件 {plugin}",
                    "{label}  {source} · 外掛 {plugin}",
                    "{label}  {source} · {plugin} plugin"
                )
            }
            None => format!("{label}  {source}"),
        }
    } else if let Some(kind) = kind {
        format!("{source} · {kind}")
    } else {
        source
    };
    let (top, width, lines) = if layout.single {
        (SINGLE_TITLE_TOP, layout.right - layout.left, 1)
    } else if shifted_for_batch_back {
        (TITLE_HEIGHT + TITLE_TOP + 30., TITLE_WIDTH, 2)
    } else {
        (TITLE_HEIGHT + TITLE_TOP, TITLE_WIDTH, 2)
    };
    div()
        .absolute()
        .left(px(layout.left))
        .top(px(top))
        .w(px(width))
        .child(
            div()
                .text_size(px(20.))
                .line_height(px(26.))
                .font_weight(FontWeight::SEMIBOLD)
                .line_clamp(lines)
                .child(spec.title.clone()),
        )
        .child(
            div()
                .mt(px(4.))
                .text_size(px(12.))
                .text_color(theme::ink_2())
                .truncate()
                .child(subtitle),
        )
}

/// 当前未完成（下载中 / 暂停中）的任务是否支持底栏直达「边下边播」。
/// HLS / 直播任务须已落盘至少 1 个分片后再展示，避免 0 B 阶段出现无效操作按钮。
fn can_stream_in_progress(row: &Row) -> bool {
    match &row.task.spec.kind {
        solen_app::Kind::Hls(_) => {
            matches!(row.task.status, Status::Running | Status::Paused)
                && crate::tasks::Amount::of(row).is_some_and(|amount| amount.done > 0)
        }
        solen_app::Kind::Torrent(_) => row.task.status == Status::Running,
        solen_app::Kind::File(file) => {
            matches!(row.task.status, Status::Running | Status::Paused)
                && file
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(solen_app::is_streamable_media)
        }
        _ => false,
    }
}

/// 当前任务是否支持签发本机 `127.0.0.1` 流地址（用于下拉菜单中的「复制本机流地址」）。
fn supports_stream_service(row: &Row) -> bool {
    match &row.task.spec.kind {
        solen_app::Kind::Hls(_) => {
            matches!(
                row.task.status,
                Status::Running | Status::Paused | Status::Done
            )
        }
        solen_app::Kind::Torrent(_) => matches!(row.task.status, Status::Running | Status::Done),
        solen_app::Kind::File(file) => {
            matches!(
                row.task.status,
                Status::Running | Status::Paused | Status::Done
            ) && file
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(solen_app::is_streamable_media)
        }
        solen_app::Kind::Web(_) => row.task.status == Status::Done,
        _ => false,
    }
}

/// 将播放器秒数格式化为 `MM:SS` 或 `HH:MM:SS`。
fn format_player_secs(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "00:00".to_owned();
    }
    let total = secs.round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1440 × 900、列表一栏 592 宽时与稿一致：舞台从 656 起，圆心 (1030, 372)，半径 150。
    #[test]
    fn the_stage_matches_the_mockup() {
        let layout = Layout::beside(612., 1440., 900.);
        assert_eq!(layout.left, 656.);
        assert_eq!(layout.center, (1030., 372.));
        assert_eq!(layout.radius, 150.);
        assert_eq!(Layout::beside(612., 1440., 500.).radius, MIN_RADIUS);
    }

    /// 单栏（稿 C11）：720 × 900 时圆心 (360, 330)、半径 150；窗口最小时圆盘在标题块下面。
    #[test]
    fn a_single_column_centers_the_disc_below_the_title() {
        let layout = Layout::single(720., 900.);
        assert_eq!((layout.center, layout.radius), ((360., 330.), 150.));
        let least = Layout::single(super::super::MIN_WIDTH, super::super::MIN_HEIGHT);
        assert!(least.center.1 - least.radius >= SINGLE_TITLE_BOTTOM);
    }
}
