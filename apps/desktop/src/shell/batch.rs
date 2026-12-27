//! 批次舞台：批量预览（稿 B1）、进行中与等你处理联动（稿 B2）、部分失败按种类分组与只重试失败项（稿 B3）、窄窗单栏收窄版式（稿 N2）。

use std::collections::{BTreeSet, HashSet};
use std::num::NonZeroU32;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Div, Entity, Focusable as _, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, UniformListScrollHandle, Window,
    canvas, div, point, px, uniform_list,
};
use solen_app::web::Preference as WebPreference;
use solen_app::{
    Ask, Batch, BatchAttention, BatchDuplicate, BatchId, BatchItem, BatchItemId, BatchItemOverride,
    BatchMediaKind, BatchPhase, BatchProbeState, BatchUnusable, FailureKind, Kind, MergedBasis,
    PageAsk, Stage, Status, SuspectedBasis, TaskId,
};
use solen_scene::Mode;

use super::Shell;
use super::list::{Group, batch_group};
use super::skeleton::{BACK_TOP, Layout};
use crate::signals::Level;
use crate::stage;
use crate::tasks::{Amount, FileAmount, Row, Tasks, finished_text};
use crate::ui::TITLE_HEIGHT;
use crate::widgets::{
    self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind as ButtonKind, Line, Size, Stat, Toward,
};
use crate::{clock, format, theme};

/// 预览分类标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum PreviewTab {
    #[default]
    All,
    Ready,
    Probing,
    NeedsAttention,
    Merged,
    Existing,
    Suspected,
    Unusable,
}

/// 预览表的排序列。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum PreviewSort {
    #[default]
    Ordinal,
    Name,
    Kind,
    Size,
    State,
}

/// 预览表二级菜单弹出项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PreviewDropdown {
    Kind,
    Extension,
    MinSize,
}

/// 已开始批次舞台的状态分类标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum ActiveTab {
    #[default]
    All,
    Waiting,
    Running,
    Queued,
    Done,
    Failed,
}

/// 最小大小筛选档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum MinSizeFilter {
    #[default]
    Any,
    Mb10,
    Mb100,
    Gb1,
}

impl MinSizeFilter {
    const ALL: [Self; 4] = [Self::Any, Self::Mb10, Self::Mb100, Self::Gb1];

    fn min_bytes(self) -> u64 {
        match self {
            Self::Any => 0,
            Self::Mb10 => 10 * 1024 * 1024,
            Self::Mb100 => 100 * 1024 * 1024,
            Self::Gb1 => 1024 * 1024 * 1024,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Any => tr!("不限大小", "不限大小", "Any size"),
            Self::Mb10 => "≥ 10 MB",
            Self::Mb100 => "≥ 100 MB",
            Self::Gb1 => "≥ 1 GB",
        }
    }

    fn button_label(self) -> &'static str {
        match self {
            Self::Any => tr!("最小大小 ▾", "最小大小 ▾", "Min size ▾"),
            Self::Mb10 => "≥ 10 MB ▾",
            Self::Mb100 => "≥ 100 MB ▾",
            Self::Gb1 => "≥ 1 GB ▾",
        }
    }
}

struct LinkCorrection {
    item_id: BatchItemId,
    input: Entity<InputState>,
    error: Option<String>,
    _sub: Subscription,
}

enum BatchDiscard {
    Preview,
    All,
    Failed {
        kind: FailureKind,
        ids: HashSet<TaskId>,
    },
}

/// 绑定到当前选中批次的界面局部交互状态。
pub(super) struct BatchStageState {
    pub batch_id: BatchId,
    pub preview_tab: PreviewTab,
    pub active_tab: ActiveTab,
    pub auto_switched_failed_tab: bool,
    pub sort_by: PreviewSort,
    pub sort_desc: bool,
    pub kind_filter: Option<BatchMediaKind>,
    pub ext_filter: Option<String>,
    pub min_size: MinSizeFilter,
    pub dropdown: Option<PreviewDropdown>,
    pub narrow_filter_open: bool,
    pub narrow_prefs_open: bool,
    pub active_search_open: bool,
    pub focused_index: usize,
    confirm_discard: Option<BatchDiscard>,
    correction: Option<LinkCorrection>,
    pub editing_title: Option<(Entity<InputState>, Subscription)>,
    pub search_input: Entity<InputState>,
    pub _search_sub: Subscription,
    pub naming_input: Entity<InputState>,
    pub _naming_sub: Subscription,
    pub naming_synced: String,
    pub override_editor: Option<(BatchItemId, Entity<InputState>, Subscription)>,
    pub preview_scroll: UniformListScrollHandle,
    pub active_scroll: UniformListScrollHandle,
}

impl BatchStageState {
    pub fn new(batch: &Batch, window: &mut Window, cx: &mut Context<Shell>) -> BatchStageState {
        let batch_id = batch.id;
        let search_input = cx.new(|cx| {
            crate::i18n::input(window, cx, || {
                tr!("在本批中搜索", "在本批中搜尋", "Search in batch")
            })
        });
        let search_sub = cx.subscribe_in(
            &search_input,
            window,
            |this: &mut Shell, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    if let Some(st) = &mut this.batch_stage {
                        st.focused_index = 0;
                    }
                    cx.notify();
                }
            },
        );
        let initial_tpl = batch.preferences.naming_template.clone();
        let naming_input = cx.new(|cx| {
            let mut state = crate::i18n::input(window, cx, || {
                tr!(
                    "如 {序号} {标题}",
                    "如 {序號} {標題}",
                    "e.g. {index} {title}"
                )
            });
            if !initial_tpl.is_empty() {
                state.set_value(initial_tpl.clone(), window, cx);
            }
            state
        });
        let naming_sub = cx.subscribe_in(
            &naming_input,
            window,
            move |this: &mut Shell, input, event: &InputEvent, _, cx| {
                if matches!(
                    event,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) {
                    let val = input.read(cx).value().to_string();
                    this.commit_batch_naming_template(batch_id, val, cx);
                }
            },
        );
        BatchStageState {
            batch_id,
            preview_tab: PreviewTab::All,
            active_tab: ActiveTab::All,
            auto_switched_failed_tab: false,
            sort_by: PreviewSort::Ordinal,
            sort_desc: false,
            kind_filter: None,
            ext_filter: None,
            min_size: MinSizeFilter::Any,
            dropdown: None,
            narrow_filter_open: false,
            narrow_prefs_open: false,
            active_search_open: false,
            focused_index: 0,
            confirm_discard: None,
            correction: None,
            editing_title: None,
            search_input,
            _search_sub: search_sub,
            naming_input,
            _naming_sub: naming_sub,
            naming_synced: initial_tpl,
            override_editor: None,
            preview_scroll: UniformListScrollHandle::new(),
            active_scroll: UniformListScrollHandle::new(),
        }
    }
}

impl Shell {
    /// 同步当前选中批次的舞台局部状态（切换批次时新建，外部修改命名模板或进入部分失败态时同步）。
    pub(super) fn sync_batch_stage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(batch_id) = self.list.read(cx).selected_batch() else {
            self.batch_stage = None;
            return;
        };
        let batch_opt = self.tasks.read(cx).batch(batch_id).cloned();
        let Some(batch) = batch_opt else {
            self.batch_stage = None;
            return;
        };
        if self
            .batch_stage
            .as_ref()
            .is_none_or(|st| st.batch_id != batch_id)
        {
            self.batch_stage = Some(BatchStageState::new(&batch, window, cx));
        }
        if let Some(st) = &mut self.batch_stage {
            if st.correction.as_ref().is_some_and(|editor| {
                batch.phase != BatchPhase::Previewing
                    || !batch.items.iter().any(|item| {
                        item.id == editor.item_id && item.can_correct_link(&batch.source)
                    })
            }) {
                st.correction = None;
                self.stage_focus.focus(window, cx);
            }
            if batch.phase == BatchPhase::Previewing {
                if st.naming_synced != batch.preferences.naming_template
                    && !st.naming_input.read(cx).focus_handle(cx).is_focused(window)
                {
                    let next_tpl = batch.preferences.naming_template.clone();
                    st.naming_synced.clone_from(&next_tpl);
                    st.naming_input
                        .update(cx, |input, cx| input.set_value(next_tpl, window, cx));
                }
                let tab_cnt = match st.preview_tab {
                    PreviewTab::All => batch.items.len(),
                    PreviewTab::Ready => batch
                        .items
                        .iter()
                        .filter(|i| matches!(i.probe_state, BatchProbeState::Ready))
                        .count(),
                    PreviewTab::Probing => batch
                        .items
                        .iter()
                        .filter(|i| matches!(i.probe_state, BatchProbeState::Probing))
                        .count(),
                    PreviewTab::NeedsAttention => batch
                        .items
                        .iter()
                        .filter(|i| matches!(i.probe_state, BatchProbeState::NeedsAttention { .. }))
                        .count(),
                    PreviewTab::Merged => batch
                        .items
                        .iter()
                        .filter(|i| i.merged_lines.len() > 1)
                        .count(),
                    PreviewTab::Existing => batch
                        .items
                        .iter()
                        .filter(|i| matches!(i.duplicate, BatchDuplicate::ExistingTask { .. }))
                        .count(),
                    PreviewTab::Suspected => batch
                        .items
                        .iter()
                        .filter(|i| matches!(i.duplicate, BatchDuplicate::Suspected { .. }))
                        .count(),
                    PreviewTab::Unusable => batch
                        .items
                        .iter()
                        .filter(|i| matches!(i.probe_state, BatchProbeState::Unusable { .. }))
                        .count(),
                };
                if st.preview_tab != PreviewTab::All && tab_cnt == 0 {
                    st.preview_tab = PreviewTab::All;
                }
                let vis_len = filtered_preview_indices(&batch, st, cx).len();
                st.focused_index = if vis_len == 0 {
                    0
                } else {
                    st.focused_index.min(vis_len - 1)
                };
            }
            if batch.phase == BatchPhase::Active {
                if matches!(st.confirm_discard, Some(BatchDiscard::Preview)) {
                    st.confirm_discard = None;
                    self.stage_focus.focus(window, cx);
                }
                if !st.active_search_open && !st.search_input.read(cx).value().is_empty() {
                    st.search_input
                        .update(cx, |input, cx| input.set_value(String::new(), window, cx));
                }
                let tasks = self.tasks.read(cx);
                let members: Vec<&Row> = tasks
                    .rows()
                    .iter()
                    .filter(|r| r.task.batch_id == Some(batch_id))
                    .collect();
                if !st.auto_switched_failed_tab {
                    let only_failed_left = !members.is_empty()
                        && batch_group(&batch, &members) == Group::Waiting
                        && members
                            .iter()
                            .any(|r| matches!(r.task.status, Status::Failed(_)))
                        && !members
                            .iter()
                            .any(|r| matches!(r.task.status, Status::Waiting(_)));
                    if only_failed_left {
                        st.active_tab = ActiveTab::Failed;
                        st.auto_switched_failed_tab = true;
                    }
                }
                if st.active_tab != ActiveTab::All {
                    let tab_cnt = match st.active_tab {
                        ActiveTab::All => members.len(),
                        ActiveTab::Waiting => members
                            .iter()
                            .filter(|r| {
                                matches!(
                                    r.task.status,
                                    Status::Waiting(_) | Status::DiscardUnfinished
                                )
                            })
                            .count(),
                        ActiveTab::Running => members
                            .iter()
                            .filter(|r| {
                                matches!(r.task.status, Status::Running | Status::Preparing)
                            })
                            .count(),
                        ActiveTab::Queued => members
                            .iter()
                            .filter(|r| r.task.status == Status::Queued)
                            .count(),
                        ActiveTab::Done => members
                            .iter()
                            .filter(|r| r.task.status == Status::Done)
                            .count(),
                        ActiveTab::Failed => members
                            .iter()
                            .filter(|r| matches!(r.task.status, Status::Failed(_)))
                            .count(),
                    };
                    if tab_cnt == 0 {
                        st.active_tab = ActiveTab::All;
                    }
                }
            }
        }
    }

    /// 批次舞台当前是否正打开了二级弹出浮层、行内标题编辑或放弃确认（打开时键盘上下文收紧为 `SHELL`，阻断 Enter/Space/方向键穿透）。
    pub(super) fn has_open_batch_popup(&self) -> bool {
        self.batch_stage.as_ref().is_some_and(|st| {
            st.override_editor.is_some()
                || st.dropdown.is_some()
                || st.editing_title.is_some()
                || st.confirm_discard.is_some()
                || st.correction.is_some()
        })
    }

    /// 批次舞台是否有打开的二级弹出层或行内编辑，按 Esc 时优先收起（返回 true 表示已消费 Esc）。
    pub(super) fn dismiss_batch_layer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let has_override_editor = self
            .batch_stage
            .as_ref()
            .is_some_and(|st| st.override_editor.is_some());
        if has_override_editor {
            self.commit_override_custom_name(cx);
            if let Some(st) = &mut self.batch_stage {
                st.override_editor = None;
            }
            self.stage_focus.focus(window, cx);
            cx.notify();
            return true;
        }
        let Some(st) = &mut self.batch_stage else {
            return false;
        };
        if st.dropdown.take().is_some() {
            cx.notify();
            return true;
        }
        if st.editing_title.take().is_some() {
            cx.notify();
            return true;
        }
        if st.confirm_discard.take().is_some() || st.correction.take().is_some() {
            self.stage_focus.focus(window, cx);
            cx.notify();
            return true;
        }
        if !st.search_input.read(cx).value().is_empty() {
            st.search_input
                .update(cx, |input, cx| input.set_value(String::new(), window, cx));
            cx.notify();
            return true;
        }
        if st.active_search_open {
            st.active_search_open = false;
            cx.notify();
            return true;
        }
        if st.narrow_filter_open {
            st.narrow_filter_open = false;
            cx.notify();
            return true;
        }
        if st.narrow_prefs_open {
            st.narrow_prefs_open = false;
            cx.notify();
            return true;
        }
        false
    }

    /// 上下键按当前筛选和排序结果移动预览表高亮行。
    pub(super) fn batch_step_focus(&mut self, down: bool, cx: &mut Context<Self>) -> bool {
        let Some(batch_id) = self.list.read(cx).selected_batch() else {
            return false;
        };
        let count = {
            let tasks = self.tasks.read(cx);
            let Some(batch) = tasks.batch(batch_id) else {
                return false;
            };
            if batch.phase != BatchPhase::Previewing {
                return false;
            }
            let Some(st) = &self.batch_stage else {
                return false;
            };
            filtered_preview_indices(batch, st, cx).len()
        };
        if count == 0 {
            return true;
        }
        if let Some(st) = &mut self.batch_stage {
            st.focused_index = if down {
                (st.focused_index + 1).min(count - 1)
            } else {
                st.focused_index.saturating_sub(1)
            };
            st.preview_scroll
                .scroll_to_item(st.focused_index, gpui_kit::ScrollStrategy::Top);
        }
        cx.notify();
        true
    }

    pub(super) fn batch_space_action(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(batch_id) = self.list.read(cx).selected_batch() else {
            return false;
        };
        let action = {
            let tasks = self.tasks.read(cx);
            let Some(batch) = tasks.batch(batch_id) else {
                return false;
            };
            if batch.phase == BatchPhase::Previewing {
                let Some(st) = &self.batch_stage else {
                    return false;
                };
                let visible = filtered_preview_indices(batch, st, cx);
                let idx = st.focused_index.min(visible.len().saturating_sub(1));
                visible
                    .get(idx)
                    .and_then(|&item_idx| {
                        let item = &batch.items[item_idx];
                        item.can_check().then_some((item.id, !item.checked))
                    })
                    .map(Err)
            } else {
                let has_active = tasks.rows().iter().any(|r| {
                    r.task.batch_id == Some(batch_id)
                        && matches!(
                            r.task.status,
                            Status::Running | Status::Preparing | Status::Queued
                        )
                });
                Some(Ok(has_active))
            }
        };
        match action {
            Some(Err((item_id, next_checked))) => {
                self.tasks.update(cx, |tasks, cx| {
                    tasks.set_batch_checked(batch_id, &[item_id], next_checked, cx);
                });
            }
            Some(Ok(true)) => self.request_batch_pause(batch_id, window, cx),
            Some(Ok(false)) => {
                self.tasks
                    .update(cx, |tasks, cx| tasks.resume_batch(batch_id, cx));
            }
            None => {}
        }
        true
    }

    pub(super) fn batch_select_all(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(st) = self
            .batch_stage
            .as_ref()
            .filter(|s| Some(s.batch_id) == self.list.read(cx).selected_batch())
        else {
            return false;
        };
        let Some(batch) = self.tasks.read(cx).batch(st.batch_id) else {
            return false;
        };
        if batch.phase == BatchPhase::Previewing && !self.has_open_batch_popup() {
            let ids = checkable_ids(batch, &filtered_preview_indices(batch, st, cx));
            if !ids.is_empty() {
                self.tasks.update(cx, |tasks, cx| {
                    tasks.set_batch_checked(st.batch_id, &ids, true, cx)
                });
            }
        }
        true
    }

    /// 从列表进入预览表，或编辑当前行。开始下载和失败重试均需单独确认操作。
    pub(super) fn batch_primary_action(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(batch_id) = self.list.read(cx).selected_batch() else {
            return false;
        };
        let Some(st) = self.batch_stage.as_ref().filter(|s| s.batch_id == batch_id) else {
            return true;
        };
        let Some(batch) = self.tasks.read(cx).batch(batch_id) else {
            return true;
        };
        if batch.phase != BatchPhase::Previewing || self.has_open_batch_popup() {
            return true;
        }
        if !self.stage_focus.is_focused(window) {
            self.stage_focus.focus(window, cx);
            return true;
        }
        let visible = filtered_preview_indices(batch, st, cx);
        if let Some(&index) = visible.get(st.focused_index) {
            let item = &batch.items[index];
            if item.can_correct_link(&batch.source) {
                self.open_link_correction(batch_id, item.id, window, cx);
            } else if item.probe_state.checkable() {
                self.open_item_override_editor(batch_id, item.id, window, cx);
            }
        }
        true
    }

    fn commit_batch_naming_template(
        &mut self,
        batch_id: BatchId,
        template: String,
        cx: &mut Context<Self>,
    ) {
        let prefs = {
            let tasks = self.tasks.read(cx);
            let Some(batch) = tasks.batch(batch_id) else {
                return;
            };
            if batch.phase != BatchPhase::Previewing
                || batch.preferences.naming_template == template
            {
                return;
            }
            let mut p = batch.preferences.clone();
            p.naming_template = template.clone();
            p
        };
        if let Some(st) = &mut self.batch_stage
            && st.batch_id == batch_id
        {
            st.naming_synced = template;
        }
        self.tasks.update(cx, |tasks, cx| {
            tasks.set_batch_preferences(batch_id, prefs, cx);
        });
    }

    fn commit_naming_template_if_dirty(&mut self, batch_id: BatchId, cx: &mut Context<Self>) {
        let val = self
            .batch_stage
            .as_ref()
            .filter(|st| st.batch_id == batch_id)
            .map(|st| st.naming_input.read(cx).value().to_string());
        if let Some(val) = val {
            self.commit_batch_naming_template(batch_id, val, cx);
        }
    }

    fn commit_override_custom_name(&mut self, cx: &mut Context<Self>) {
        let pending = self.batch_stage.as_ref().and_then(|st| {
            st.override_editor.as_ref().map(|(item_id, inp, _)| {
                (
                    st.batch_id,
                    *item_id,
                    inp.read(cx).value().trim().to_owned(),
                )
            })
        });
        if let Some((batch_id, item_id, text)) = pending {
            let desired = (!text.is_empty()).then_some(text);
            let next_ov = self
                .tasks
                .read(cx)
                .batch(batch_id)
                .and_then(|b| b.items.iter().find(|i| i.id == item_id))
                .and_then(|it| {
                    if it.overrides.custom_name == desired {
                        None
                    } else {
                        let mut next = it.overrides.clone();
                        next.custom_name = desired;
                        Some(next)
                    }
                });
            if let Some(next_ov) = next_ov {
                self.tasks.update(cx, |tasks, cx| {
                    tasks.set_batch_item_override(batch_id, item_id, next_ov, cx);
                });
            }
        }
    }

    fn begin_edit_batch_title(
        &mut self,
        batch_id: BatchId,
        current: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx);
            state.set_value(current, window, cx);
            state.focus(window, cx);
            state
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this: &mut Self, input, event: &InputEvent, _, cx| match event {
                InputEvent::PressEnter { .. } | InputEvent::Blur => {
                    let next = input.read(cx).value().trim().to_owned();
                    if let Some(st) = &mut this.batch_stage {
                        st.editing_title = None;
                    }
                    if !next.is_empty() {
                        this.tasks
                            .update(cx, |tasks, cx| tasks.rename_batch(batch_id, &next, cx));
                    }
                    cx.notify();
                }
                _ => {}
            },
        );
        if let Some(st) = &mut self.batch_stage
            && st.batch_id == batch_id
        {
            st.editing_title = Some((input, sub));
            cx.notify();
        }
    }

    fn pick_batch_folder(
        &mut self,
        batch_id: BatchId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("选择", "選擇", "Choose").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = picked.await;
            let _gone = this.update(cx, |this, cx| {
                let folder = match result {
                    Ok(Ok(Some(paths))) => paths.into_iter().next(),
                    Ok(Ok(None)) => None,
                    Ok(Err(error)) => {
                        this.tell(
                            tr_format!(
                                "无法选择保存目录：{error}",
                                "無法選擇儲存目錄：{error}",
                                "Could not choose a folder. {error}"
                            ),
                            cx,
                        );
                        return;
                    }
                    Err(error) => {
                        this.tell(
                            tr_format!(
                                "选择保存目录时出错：{error}",
                                "選擇儲存目錄時出錯：{error}",
                                "Folder picker failed. {error}"
                            ),
                            cx,
                        );
                        return;
                    }
                };
                let Some(folder) = folder else {
                    return;
                };
                this.commit_naming_template_if_dirty(batch_id, cx);
                let Some(batch) = this.tasks.read(cx).batch(batch_id) else {
                    return;
                };
                let mut prefs = batch.preferences.clone();
                prefs.folder = folder;
                prefs.auto_categorize = false;
                this.tasks.update(cx, |tasks, cx| {
                    tasks.set_batch_preferences(batch_id, prefs, cx);
                });
            });
        })
        .detach();
    }

    fn open_link_correction(
        &mut self,
        batch_id: BatchId,
        item_id: BatchItemId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(st) = self
            .batch_stage
            .as_mut()
            .filter(|st| st.batch_id == batch_id)
        else {
            return;
        };
        let input = cx.new(|cx| {
            let state = crate::i18n::input(window, cx, || {
                tr!(
                    "粘贴一条链接或磁力链接",
                    "貼上一條連結或磁力連結",
                    "Paste one URL or magnet link"
                )
            });
            state.focus(window, cx);
            state
        });
        let sub =
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { .. } => this.submit_link_correction(window, cx),
                    InputEvent::Change => {
                        if let Some(editor) = this
                            .batch_stage
                            .as_mut()
                            .and_then(|st| st.correction.as_mut())
                        {
                            editor.error = None;
                        }
                        cx.notify();
                    }
                    _ => {}
                },
            );
        st.correction = Some(LinkCorrection {
            item_id,
            input,
            error: None,
            _sub: sub,
        });
        cx.notify();
    }

    fn submit_link_correction(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(st) = &mut self.batch_stage else {
            return;
        };
        let Some(editor) = &mut st.correction else {
            return;
        };
        let value = editor.input.read(cx).value();
        match self
            .tasks
            .read(cx)
            .service()
            .correct_batch_link(st.batch_id, editor.item_id, &value)
        {
            Ok(_) => {
                st.correction = None;
                self.stage_focus.focus(window, cx);
            }
            Err(error) => {
                editor.error = Some(crate::i18n::error(&error));
                editor.input.update(cx, |input, cx| input.focus(window, cx));
            }
        }
        cx.notify();
    }

    fn render_link_correction(
        &self,
        batch: &Batch,
        editor: &LinkCorrection,
        layout: Layout,
        cx: &Context<Self>,
    ) -> AnyElement {
        let Some(item) = batch.items.iter().find(|i| i.id == editor.item_id) else {
            return div().into_any_element();
        };
        let position = item.display_title();
        let shell = cx.entity().downgrade();
        let input = Input::new(&editor.input)
            .appearance(false)
            .on_paste(move |item, _, cx| {
                let Some(text) = item.text() else {
                    return false;
                };
                crate::clipboard::mark_consumed(&text);
                if !text.trim().contains(['\r', '\n']) && !solen_app::curl::is_command(&text) {
                    return false;
                }
                let _ = shell.update(cx, |this, cx| {
                    if let Some(editor) = this
                        .batch_stage
                        .as_mut()
                        .and_then(|st| st.correction.as_mut())
                    {
                        editor.error = Some(
                            tr!(
                                "一次只能补填一条链接。请在主输入栏单独粘贴完整 cURL 命令。",
                                "一次只能補填一條連結。請在主輸入欄單獨貼上完整 cURL 指令。",
                                "Enter one link. Paste full cURL commands in the main input."
                            )
                            .to_owned(),
                        );
                        cx.notify();
                    }
                });
                true
            });
        self.batch_dialog(
            layout,
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(tr_format!(
                            "补填链接 · {position}",
                            "補填連結 · {position}",
                            "Enter link · {position}"
                        )),
                )
                .child(widgets::input_frame().w_full().child(input))
                .children(
                    editor
                        .error
                        .as_ref()
                        .map(|err| widgets::error_text(err.clone()).text_size(px(12.))),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            Button::new(
                                "batch-correction-cancel",
                                tr!("取消", "取消", "Cancel"),
                                ButtonKind::Secondary,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.dismiss_batch_layer(window, cx);
                                },
                            )),
                        )
                        .child(
                            Button::new(
                                "batch-correction-apply",
                                tr!("更新预览", "更新預覽", "Update preview"),
                                ButtonKind::Primary,
                            )
                            .disabled(editor.input.read(cx).value().trim().is_empty())
                            .on_click(cx.listener(
                                |this, _, window, cx| this.submit_link_correction(window, cx),
                            )),
                        ),
                ),
        )
    }

    fn open_item_override_editor(
        &mut self,
        batch_id: BatchId,
        item_id: BatchItemId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_override_custom_name(cx);
        let current_custom = self
            .tasks
            .read(cx)
            .batch(batch_id)
            .and_then(|b| b.items.iter().find(|i| i.id == item_id))
            .and_then(|i| i.overrides.custom_name.clone())
            .unwrap_or_default();
        if let Some(st) = &mut self.batch_stage
            && st
                .override_editor
                .as_ref()
                .is_some_and(|(id, _, _)| *id == item_id)
        {
            st.override_editor = None;
            cx.notify();
            return;
        }
        let input = cx.new(|cx| {
            let mut state = crate::i18n::input(window, cx, || {
                tr!(
                    "留空跟随批量命名规则",
                    "留空跟隨批次命名規則",
                    "Blank uses batch naming rule"
                )
            });
            if !current_custom.is_empty() {
                state.set_value(current_custom, window, cx);
            }
            state.focus(window, cx);
            state
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this: &mut Self, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let text = input.read(cx).value().trim().to_owned();
                    let next_ov = this
                        .tasks
                        .read(cx)
                        .batch(batch_id)
                        .and_then(|b| b.items.iter().find(|i| i.id == item_id))
                        .map(|item| {
                            let mut ov = item.overrides.clone();
                            ov.custom_name = (!text.is_empty()).then_some(text);
                            ov
                        });
                    if let Some(ov) = next_ov {
                        this.tasks.update(cx, |tasks, cx| {
                            tasks.set_batch_item_override(batch_id, item_id, ov, cx);
                        });
                    }
                }
            },
        );
        if let Some(st) = &mut self.batch_stage
            && st.batch_id == batch_id
        {
            st.dropdown = None;
            st.override_editor = Some((item_id, input, sub));
            cx.notify();
        }
    }

    /// 渲染批次舞台（按 `batch.phase` 分发预览舞台 `B1`/`N2` 或进行中/部分失败舞台 `B2`/`B3`/`N2`）。
    pub(super) fn render_batch_stage(
        &self,
        batch: &Batch,
        layout: Layout,
        now: Instant,
        cx: &Context<Self>,
    ) -> Div {
        match batch.phase {
            BatchPhase::Previewing => self.render_batch_preview_stage(batch, layout, cx),
            BatchPhase::Active => self.render_batch_active_stage(batch, layout, now, cx),
        }
    }

    /// 单栏顶部返回任务列表的一行（用于单栏批次舞台）。
    fn render_batch_back_to_list(&self, batch_id: BatchId, left: f32, cx: &Context<Self>) -> Div {
        let tasks = self.tasks.read(cx);
        let others = tasks
            .rows()
            .iter()
            .filter(|row| row.task.batch_id != Some(batch_id) && row.needs_user())
            .count()
            + tasks
                .batches()
                .iter()
                .filter(|b| b.id != batch_id && b.phase == BatchPhase::Previewing)
                .count();
        div()
            .absolute()
            .left(px(left))
            .top(px(BACK_TOP))
            .flex()
            .items_center()
            .gap(px(12.))
            .child(
                Button::new(
                    "batch-back-to-list",
                    tr!("‹ 任务", "‹ 任務", "‹ Tasks"),
                    ButtonKind::Secondary,
                )
                .size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.viewing = false;
                    cx.notify();
                })),
            )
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

    /// 渲染左上角批次标题块（支持点击原地改名）。
    fn render_batch_header(
        &self,
        batch: &Batch,
        subtitle: String,
        mini_radius: f32,
        cx: &Context<Self>,
    ) -> Div {
        let batch_id = batch.id;
        let current_title = batch.title.clone();
        let editing = self
            .batch_stage
            .as_ref()
            .filter(|st| st.batch_id == batch_id)
            .and_then(|st| st.editing_title.as_ref().map(|(inp, _)| inp.clone()));
        let title_el: AnyElement = match editing {
            Some(input) => widgets::input_frame()
                .w(px(320.))
                .h(px(32.))
                .child(Input::new(&input).appearance(false))
                .into_any_element(),
            None => div()
                .id("batch-title-edit")
                .cursor_pointer()
                .rounded(px(6.))
                .px(px(4.))
                .ml(px(-4.))
                .hover(|s| s.bg(theme::wash()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.begin_edit_batch_title(batch_id, current_title.clone(), window, cx);
                }))
                .child(
                    div()
                        .text_size(px(if mini_radius < 26. { 18. } else { 20. }))
                        .font_weight(FontWeight::SEMIBOLD)
                        .truncate()
                        .child(batch.title.clone()),
                )
                .into_any_element(),
        };
        div()
            .h(px(mini_radius * 2.))
            .pl(px(mini_radius * 2. + 16.))
            .flex()
            .flex_col()
            .justify_center()
            .gap(px(3.))
            .child(title_el)
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme::ink_2())
                    .truncate()
                    .child(subtitle),
            )
    }

    /// 批量预览舞台（稿 B1 / 窄窗稿 N2）。
    fn render_batch_preview_stage(&self, batch: &Batch, layout: Layout, cx: &Context<Self>) -> Div {
        let Some(st) = self.batch_stage.as_ref().filter(|s| s.batch_id == batch.id) else {
            return div();
        };
        let batch_id = batch.id;
        let single = layout.single;
        let mini_radius = if single { 24. } else { 28. };
        let top_y = if single {
            BACK_TOP + 42.
        } else {
            TITLE_HEIGHT + 46.
        };

        let total = batch.items.len();
        let probed_done = batch
            .items
            .iter()
            .filter(|i| !matches!(i.probe_state, BatchProbeState::Probing))
            .count();
        let progress = if total == 0 {
            1.0
        } else {
            (probed_done as f32 / total as f32).clamp(0.05, 1.0)
        };
        let disc_mode = if probed_done < total {
            Mode::Downloading {
                progress,
                speed: 0.0,
            }
        } else {
            Mode::Asking
        };
        let disc = stage::disc(
            point(px(layout.left + mini_radius), px(top_y + mini_radius)),
            mini_radius,
            disc_mode,
            div(),
            cx,
        );

        // 统计各分类计数与已勾选总大小
        let mut ready_cnt = 0usize;
        let mut probing_cnt = 0usize;
        let mut attn_cnt = 0usize;
        let mut merged_rows_cnt = 0usize;
        let mut existing_cnt = 0usize;
        let mut suspected_cnt = 0usize;
        let mut unusable_cnt = 0usize;
        let mut checked_cnt = 0usize;
        let mut checked_bytes = 0u64;
        let mut unknown_size_cnt = 0usize;

        for item in &batch.items {
            if item.merged_lines.len() > 1 {
                merged_rows_cnt += 1;
            }
            match &item.duplicate {
                BatchDuplicate::ExistingTask { .. } => existing_cnt += 1,
                BatchDuplicate::Suspected { .. } => suspected_cnt += 1,
                BatchDuplicate::None => {}
            }
            match &item.probe_state {
                BatchProbeState::Ready => ready_cnt += 1,
                BatchProbeState::Probing => probing_cnt += 1,
                BatchProbeState::NeedsAttention { .. } => attn_cnt += 1,
                BatchProbeState::Unusable { .. } => unusable_cnt += 1,
            }
            if item.checked && item.can_check() {
                checked_cnt += 1;
                if let Some(sz) = item.meta.size {
                    checked_bytes = checked_bytes.saturating_add(sz);
                } else {
                    unknown_size_cnt += 1;
                }
            }
        }

        let subtitle = {
            let mut parts = vec![tr_format!("{total} 条", "{total} 條", "{total} items")];
            if probing_cnt > 0 {
                parts.push(tr_format!(
                    "探测中 {probed_done} / {total}",
                    "探測中 {probed_done} / {total}",
                    "Probing {probed_done} / {total}"
                ));
            } else {
                parts.push(tr_format!(
                    "已勾选 {checked_cnt} 项",
                    "已勾選 {checked_cnt} 項",
                    "{checked_cnt} checked"
                ));
            }
            if unusable_cnt > 0 {
                parts.push(tr_format!(
                    "将跳过 {unusable_cnt} 项",
                    "將略過 {unusable_cnt} 項",
                    "{unusable_cnt} will be skipped"
                ));
            }
            if !single && unknown_size_cnt > 0 {
                parts.push(tr_format!(
                    "另有 {unknown_size_cnt} 项大小未知",
                    "另有 {unknown_size_cnt} 項大小未知",
                    "{unknown_size_cnt} unknown size"
                ));
            }
            parts.join(" · ")
        };

        // 分类标签栏（除「全部」外隐藏数量为 0 的标签）
        let tabs_spec: &[(PreviewTab, &'static str, usize, bool)] = &[
            (PreviewTab::All, tr!("全部", "全部", "All"), total, false),
            (
                PreviewTab::Ready,
                tr!("可下载", "可下載", "Ready"),
                ready_cnt,
                false,
            ),
            (
                PreviewTab::Probing,
                tr!("探测中", "探測中", "Probing"),
                probing_cnt,
                false,
            ),
            (
                PreviewTab::NeedsAttention,
                tr!("需要处理", "需要處理", "Needs attention"),
                attn_cnt,
                true,
            ),
            (
                PreviewTab::Merged,
                tr!("批内重复", "批內重複", "Merged"),
                merged_rows_cnt,
                false,
            ),
            (
                PreviewTab::Existing,
                tr!("列表已有", "清單已有", "In list"),
                existing_cnt,
                false,
            ),
            (
                PreviewTab::Suspected,
                tr!("疑似重复", "疑似重複", "Suspected"),
                suspected_cnt,
                true,
            ),
            (
                PreviewTab::Unusable,
                tr!("无法下载", "無法下載", "Unavailable"),
                unusable_cnt,
                false,
            ),
        ];

        let tabs_row = div()
            .id("batch-preview-tabs")
            .flex()
            .items_center()
            .gap(px(6.))
            .overflow_x_scrollbar()
            .children(
                tabs_spec
                    .iter()
                    .copied()
                    .filter(|(tab, _, cnt, _)| *tab == PreviewTab::All || *cnt > 0)
                    .map(|(tab, label, cnt, warn)| {
                        render_tab_pill(
                            ("ptab", tab as usize),
                            label,
                            cnt,
                            st.preview_tab == tab,
                            warn,
                            cx.listener(move |this, _, _, cx| {
                                if let Some(s) = &mut this.batch_stage {
                                    s.preview_tab = tab;
                                    s.focused_index = 0;
                                    cx.notify();
                                }
                            }),
                        )
                    }),
            );

        let filter_active = st.kind_filter.is_some()
            || st.ext_filter.is_some()
            || st.min_size != MinSizeFilter::Any
            || !st.search_input.read(cx).value().trim().is_empty();

        let top_controls = if single {
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(div().flex_1().min_w_0().child(tabs_row))
                        .child(
                            small_filter_pill(
                                "narrow-filter-btn",
                                tr!("筛选", "篩選", "Filter"),
                                st.narrow_filter_open || filter_active,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(s) = &mut this.batch_stage {
                                    s.narrow_filter_open = !s.narrow_filter_open;
                                    cx.notify();
                                }
                            })),
                        ),
                )
                .when(st.narrow_filter_open, |col| {
                    col.child(self.render_preview_filter_bar(batch, st, true, cx))
                })
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(tabs_row)
                .child(self.render_preview_filter_bar(batch, st, false, cx))
        };

        let table = self.render_preview_table(batch, st, single, cx);

        let prefs_section = self.render_preview_preferences(batch, st, single, cx);
        let prefs_section = if single && st.narrow_prefs_open {
            div()
                .id("batch-narrow-preferences")
                .max_h(px((layout.height - top_y - 340.).max(140.)))
                .overflow_y_scrollbar()
                .child(prefs_section)
                .into_any_element()
        } else {
            prefs_section
        };

        // 底部左侧信号与右侧放弃 / 开始下载按钮
        let merged_total = batch.merged_duplicate_count();
        let mut rec_lines = Vec::new();
        if merged_total > 0 {
            let merged_text = if merged_total == 1 {
                tr_format!(
                    "导入 {} 行 · 批内重复 1 条已合并",
                    "匯入 {} 行 · 批內重複 1 條已合併",
                    "Imported {} lines · 1 duplicate merged",
                    batch.original_count
                )
            } else {
                tr_format!(
                    "导入 {} 行 · 批内重复 {} 条已合并",
                    "匯入 {} 行 · 批內重複 {} 條已合併",
                    "Imported {} lines · {} duplicates merged",
                    batch.original_count,
                    merged_total
                )
            };
            rec_lines.push(Line {
                at: clock::local(batch.created_at, "%H:%M:%S")
                    .unwrap_or_else(|| "—".to_owned())
                    .into(),
                text: merged_text.into(),
                repeat: 1,
                warn: false,
            });
        }
        if existing_cnt > 0 {
            rec_lines.push(Line {
                at: clock::local(batch.created_at, "%H:%M:%S")
                    .unwrap_or_else(|| "—".to_owned())
                    .into(),
                text: tr_format!(
                    "列表已有 {existing_cnt} 条，默认未勾选",
                    "清單已有 {existing_cnt} 條，預設未勾選",
                    "{existing_cnt} already in list, unchecked"
                )
                .into(),
                repeat: 1,
                warn: false,
            });
        }

        if let Some(plan) = self.tasks.read(cx).preview_batch_submission(batch_id) {
            let mut matched_names: Vec<String> = Vec::new();
            for entry in &plan.items {
                if let Some(name) = &entry.matched_rule_name
                    && !matched_names.contains(name)
                {
                    matched_names.push(name.clone());
                }
            }
            if !matched_names.is_empty() {
                let joined = matched_names.join("、");
                rec_lines.push(Line {
                    at: clock::local(batch.created_at, "%H:%M:%S")
                        .unwrap_or_else(|| "—".to_owned())
                        .into(),
                    text: tr_format!(
                        "已套用规则：{joined}",
                        "已套用規則：{joined}",
                        "Rules applied: {joined}"
                    )
                    .into(),
                    repeat: 1,
                    warn: false,
                });
            }
            if plan.conflict_count > 0 {
                let conflicts = plan.conflict_count;
                rec_lines.push(Line {
                    at: clock::local(batch.created_at, "%H:%M:%S")
                        .unwrap_or_else(|| "—".to_owned())
                        .into(),
                    text: tr_format!(
                        "发现 {conflicts} 处同名冲突，将按设置处理",
                        "發現 {conflicts} 處同名衝突，將依設定處理",
                        "{conflicts} name conflicts detected"
                    )
                    .into(),
                    repeat: 1,
                    warn: true,
                });
            }
        }

        let start_label = if checked_cnt > 0 {
            tr_format!(
                "开始下载 · {checked_cnt} 项",
                "開始下載 · {checked_cnt} 項",
                "Start download · {checked_cnt}"
            )
        } else {
            tr!("开始下载", "開始下載", "Start download").to_owned()
        };
        let mut start_btn = Button::new("batch-start", start_label, ButtonKind::Primary)
            .size(Size::Large)
            .disabled(checked_cnt == 0)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.tasks
                    .update(cx, |tasks, cx| tasks.start_batch(batch_id, cx));
            }));
        if checked_bytes > 0 {
            start_btn = start_btn.detail(tr_format!(
                "约 {}",
                "約 {}",
                "≈ {}",
                format::bytes(checked_bytes)
            ));
        }

        let dropdown_overlay = st
            .dropdown
            .map(|dd| self.render_preview_dropdown_overlay(batch, st, dd, layout, top_y, cx));
        let override_overlay = st.override_editor.as_ref().and_then(|(item_id, input, _)| {
            batch
                .items
                .iter()
                .find(|i| i.id == *item_id)
                .map(|item| self.render_item_override_modal(batch, item, input, layout, cx))
        });

        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .child(self.stage_ground(layout))
            .when(single, |el| {
                el.child(self.render_batch_back_to_list(batch_id, layout.left, cx))
            })
            .when(!single, |el| {
                el.child(self.back_to_home_button(layout.left, TITLE_HEIGHT + 12., cx))
            })
            .child(disc)
            .child(
                div()
                    .absolute()
                    .left(px(layout.left))
                    .right(px(layout.margin()))
                    .top(px(top_y))
                    .bottom(px(if single { 16. } else { 24. }))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(self.render_batch_header(batch, subtitle, mini_radius, cx))
                    .child(top_controls)
                    .child(table)
                    .child(prefs_section)
                    .child(div().flex_none().h(px(1.)).bg(theme::rule()))
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(16.))
                            .child(if !single && !rec_lines.is_empty() {
                                widgets::record("batch-preview-rec", rec_lines)
                                    .flex_1()
                                    .min_w_0()
                                    .into_any_element()
                            } else {
                                div().flex_1().into_any_element()
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .items_center()
                                    .gap(px(10.))
                                    .child(
                                        Button::new(
                                            "batch-discard-preview",
                                            tr!("移除预览…", "移除預覽…", "Remove preview…"),
                                            ButtonKind::Text,
                                        )
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.request_batch_discard(
                                                    batch_id,
                                                    BatchDiscard::Preview,
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                    .child(start_btn),
                            ),
                    ),
            )
            .children(dropdown_overlay)
            .children(override_overlay)
            .children(
                st.correction
                    .as_ref()
                    .map(|editor| self.render_link_correction(batch, editor, layout, cx)),
            )
            .children(
                st.confirm_discard
                    .as_ref()
                    .map(|scope| self.render_batch_discard(batch, scope, &[], layout, cx)),
            )
    }

    fn render_preview_filter_bar(
        &self,
        _batch: &Batch,
        st: &BatchStageState,
        single: bool,
        cx: &Context<Self>,
    ) -> Div {
        let kind_label = match st.kind_filter {
            None => tr!("类型 ▾", "類型 ▾", "Type ▾").to_owned(),
            Some(k) => format!("{} ▾", media_kind_label(k)),
        };
        let ext_label = match &st.ext_filter {
            None => tr!("扩展名 ▾", "副檔名 ▾", "Extension ▾").to_owned(),
            Some(ext) => format!(".{ext} ▾"),
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(
                small_filter_pill(
                    "pfilter-kind",
                    kind_label,
                    st.kind_filter.is_some() || st.dropdown == Some(PreviewDropdown::Kind),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(s) = &mut this.batch_stage {
                        s.dropdown = (s.dropdown != Some(PreviewDropdown::Kind))
                            .then_some(PreviewDropdown::Kind);
                        cx.notify();
                    }
                })),
            )
            .child(
                small_filter_pill(
                    "pfilter-ext",
                    ext_label,
                    st.ext_filter.is_some() || st.dropdown == Some(PreviewDropdown::Extension),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(s) = &mut this.batch_stage {
                        s.dropdown = (s.dropdown != Some(PreviewDropdown::Extension))
                            .then_some(PreviewDropdown::Extension);
                        cx.notify();
                    }
                })),
            )
            .child(
                small_filter_pill(
                    "pfilter-size",
                    st.min_size.button_label(),
                    st.min_size != MinSizeFilter::Any
                        || st.dropdown == Some(PreviewDropdown::MinSize),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(s) = &mut this.batch_stage {
                        s.dropdown = (s.dropdown != Some(PreviewDropdown::MinSize))
                            .then_some(PreviewDropdown::MinSize);
                        cx.notify();
                    }
                })),
            )
            .child(
                div()
                    .w(px(if single { 180. } else { 210. }))
                    .h(px(30.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .rounded(px(8.))
                    .bg(theme::sunken())
                    .border_1()
                    .border_color(theme::rule())
                    .child(
                        Icon::new(IconName::Search)
                            .size(px(12.5))
                            .text_color(theme::ink_3()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.))
                            .child(Input::new(&st.search_input).appearance(false)),
                    ),
            )
            .when(!single, |bar| {
                bar.child(
                    div()
                        .ml_auto()
                        .text_size(px(11.5))
                        .text_color(theme::ink_3())
                        .whitespace_nowrap()
                        .child(tr!(
                            "↑↓ 选行 · 空格勾选 · ↵ 编辑",
                            "↑↓ 選列 · 空白鍵勾選 · ↵ 編輯",
                            "↑↓ Move · Space toggle · ↵ Edit"
                        )),
                )
            })
    }

    fn render_preview_table(
        &self,
        batch: &Batch,
        st: &BatchStageState,
        single: bool,
        cx: &Context<Self>,
    ) -> Div {
        let visible_indices = filtered_preview_indices(batch, st, cx);
        let checkable_visible_ids = checkable_ids(batch, &visible_indices);
        let checked_visible_cnt = visible_indices
            .iter()
            .filter(|&&idx| {
                let it = &batch.items[idx];
                it.can_check() && it.checked
            })
            .count();
        let header_tri = if checkable_visible_ids.is_empty() || checked_visible_cnt == 0 {
            TriCheck::Off
        } else if checked_visible_cnt == checkable_visible_ids.len() {
            TriCheck::All
        } else {
            TriCheck::Mid
        };
        let batch_id = batch.id;
        let next_all_checked = header_tri != TriCheck::All;
        let sort_header = |id: &'static str, col: PreviewSort, label: &'static str| {
            let arrow = if st.sort_by == col {
                if st.sort_desc { " ↓" } else { " ↑" }
            } else {
                ""
            };
            div()
                .id(id)
                .cursor_pointer()
                .hover(|s| s.text_color(theme::ink()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(s) = &mut this.batch_stage {
                        if s.sort_by == col {
                            s.sort_desc = !s.sort_desc;
                        } else {
                            s.sort_by = col;
                            s.sort_desc = false;
                        }
                        cx.notify();
                    }
                }))
                .child(format!("{label}{arrow}"))
        };

        let header = div()
            .h(px(34.))
            .px(px(10.))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .border_b_1()
            .border_color(theme::rule())
            .text_size(px(11.5))
            .text_color(theme::ink_3())
            .child(
                div()
                    .id("batch-check-all")
                    .w(px(18.))
                    .flex_none()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.stage_focus.focus(window, cx);
                        if !checkable_visible_ids.is_empty() {
                            this.tasks.update(cx, |tasks, cx| {
                                tasks.set_batch_checked(
                                    batch_id,
                                    &checkable_visible_ids,
                                    next_all_checked,
                                    cx,
                                );
                            });
                        }
                    }))
                    .child(tri_checkbox(header_tri)),
            )
            .child(div().flex_1().min_w_0().child(sort_header(
                "psort-name",
                PreviewSort::Name,
                tr!("名称", "名稱", "Name"),
            )))
            .when(!single, |hdr| {
                hdr.child(div().w(px(76.)).flex_none().child(sort_header(
                    "psort-kind",
                    PreviewSort::Kind,
                    tr!("类型", "類型", "Type"),
                )))
                .child(div().w(px(86.)).flex_none().text_right().child(sort_header(
                    "psort-size",
                    PreviewSort::Size,
                    tr!("大小", "大小", "Size"),
                )))
            })
            .child(
                div()
                    .w(px(if single { 138. } else { 196. }))
                    .flex_none()
                    .child(sort_header(
                        "psort-state",
                        PreviewSort::State,
                        tr!("状态", "狀態", "Status"),
                    )),
            )
            .child(div().w(px(24.)).flex_none());

        let count = visible_indices.len();
        let focused_idx = st.focused_index;
        let items_snapshot: Rc<Vec<PreviewRowData>> = Rc::new(
            visible_indices
                .iter()
                .map(|&idx| build_preview_row_data(batch, &batch.items[idx], self.tasks.read(cx)))
                .collect(),
        );
        let shell = cx.entity().downgrade();

        let body: AnyElement = if count == 0 {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(theme::ink_3())
                .child(tr!(
                    "没有符合筛选条件的条目",
                    "沒有符合篩選條件的項目",
                    "No matching items"
                ))
                .into_any_element()
        } else {
            let rows_data = items_snapshot.clone();
            uniform_list("batch-preview-list", count, move |range, _, _| {
                range
                    .map(|vis_i| {
                        let data = &rows_data[vis_i];
                        let item_id = data.item_id;
                        let can_check = data.can_check;
                        let next_checked = !data.checked;
                        let existing_jump = data.existing_task;
                        let focused = vis_i == focused_idx;
                        let shell_check = shell.clone();
                        let shell_focus = shell.clone();
                        let shell_jump = shell.clone();
                        let shell_more = shell.clone();

                        let status_cell: AnyElement = if data.can_correct {
                            div()
                                .id(("pcorrect", item_id.0 as u64))
                                .w(px(if single { 138. } else { 196. }))
                                .flex_none()
                                .text_size(px(12.))
                                .text_color(theme::accent())
                                .cursor_pointer()
                                .hover(|s| s.underline())
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    let _ = shell_jump.update(cx, |this, cx| {
                                        this.open_link_correction(batch_id, item_id, window, cx);
                                    });
                                })
                                .child(tr!("补填链接…", "補填連結…", "Enter link…"))
                                .into_any_element()
                        } else if let Some(tid) = existing_jump {
                            div()
                                .id(("pjump", item_id.0 as u64))
                                .w(px(if single { 138. } else { 196. }))
                                .flex_none()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .underline()
                                .cursor_pointer()
                                .hover(|s| s.text_color(theme::accent()))
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    let _ = shell_jump.update(cx, |this, cx| {
                                        this.list.update(cx, |list, cx| {
                                            list.drill_into_task(tid, batch_id, cx);
                                        });
                                    });
                                })
                                .child(data.status_text.clone())
                                .into_any_element()
                        } else {
                            div()
                                .w(px(if single { 138. } else { 196. }))
                                .flex_none()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(match data.status_tone {
                                    Tone::Normal => theme::ink_2(),
                                    Tone::Accent => theme::accent(),
                                    Tone::Warn => theme::warn(),
                                    Tone::Muted => theme::ink_3(),
                                })
                                .child(data.status_text.clone())
                                .into_any_element()
                        };

                        div()
                            .id(("pitem", item_id.0 as u64))
                            .w_full()
                            .h(px(44.))
                            .px(px(10.))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .border_b_1()
                            .border_color(theme::alpha(theme::ink(), 0.06))
                            .when(focused, |r| r.bg(theme::wash()))
                            .hover(|s| s.bg(theme::wash()))
                            .on_click(move |_, window, cx| {
                                let _ = shell_focus.update(cx, |this, cx| {
                                    this.stage_focus.focus(window, cx);
                                    if let Some(s) = &mut this.batch_stage {
                                        s.focused_index = vis_i;
                                    }
                                    if can_check {
                                        this.tasks.update(cx, |tasks, cx| {
                                            tasks.set_batch_checked(
                                                batch_id,
                                                &[item_id],
                                                next_checked,
                                                cx,
                                            );
                                        });
                                    }
                                    cx.notify();
                                });
                            })
                            .child(
                                div()
                                    .id(("pchk", item_id.0 as u64))
                                    .w(px(18.))
                                    .flex_none()
                                    .when(can_check, |c| {
                                        c.cursor_pointer().on_click(move |_, window, cx| {
                                            cx.stop_propagation();
                                            let _ = shell_check.update(cx, |this, cx| {
                                                this.stage_focus.focus(window, cx);
                                                if let Some(s) = &mut this.batch_stage {
                                                    s.focused_index = vis_i;
                                                }
                                                this.tasks.update(cx, |tasks, cx| {
                                                    tasks.set_batch_checked(
                                                        batch_id,
                                                        &[item_id],
                                                        next_checked,
                                                        cx,
                                                    );
                                                });
                                            });
                                        })
                                    })
                                    .child(row_checkbox(data.checked, can_check)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if can_check {
                                                theme::ink()
                                            } else {
                                                theme::ink_3()
                                            })
                                            .truncate()
                                            .child(data.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(theme::ink_3())
                                            .truncate()
                                            .child(if single {
                                                data.narrow_sub.clone()
                                            } else {
                                                data.sub.clone()
                                            }),
                                    ),
                            )
                            .when(!single, |row_el| {
                                row_el
                                    .child(
                                        div()
                                            .w(px(76.))
                                            .flex_none()
                                            .truncate()
                                            .text_size(px(12.))
                                            .text_color(theme::ink_2())
                                            .child(data.kind_text.clone()),
                                    )
                                    .child(
                                        div()
                                            .w(px(86.))
                                            .flex_none()
                                            .text_right()
                                            .truncate()
                                            .text_size(px(12.))
                                            .text_color(theme::ink_2())
                                            .child(data.size_text.clone()),
                                    )
                            })
                            .child(status_cell)
                            .child(if data.can_override {
                                div()
                                    .id(("pmore", item_id.0 as u64))
                                    .w(px(24.))
                                    .h(px(24.))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(6.))
                                    .text_size(px(14.))
                                    .text_color(if data.has_overrides {
                                        theme::accent()
                                    } else {
                                        theme::ink_2()
                                    })
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        let _ = shell_more.update(cx, |this, cx| {
                                            this.open_item_override_editor(
                                                batch_id, item_id, window, cx,
                                            );
                                        });
                                    })
                                    .child("…")
                                    .into_any_element()
                            } else {
                                div().w(px(24.)).flex_none().into_any_element()
                            })
                    })
                    .collect()
            })
            .track_scroll(&st.preview_scroll)
            .size_full()
            .into_any_element()
        };

        div()
            .flex_1()
            .min_h(px(140.))
            .flex()
            .flex_col()
            .rounded(px(CONTROL_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::sunken())
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(body)
                    .vertical_scrollbar(&st.preview_scroll),
            )
    }

    fn render_preview_preferences(
        &self,
        batch: &Batch,
        st: &BatchStageState,
        single: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let batch_id = batch.id;
        let prefs = &batch.preferences;
        let folder_display = {
            let base = format::path(&prefs.folder, self.home.as_deref());
            if prefs.auto_categorize && self.tasks.read(cx).settings().categorize {
                tr_format!(
                    "{base} · 按类型分目录",
                    "{base} · 依類型分目錄",
                    "{base} · By type"
                )
            } else {
                base
            }
        };

        if single && !st.narrow_prefs_open {
            let mut summary_parts = Vec::new();
            if batch.shows_video_preferences() {
                summary_parts.push(match prefs.max_height.map(NonZeroU32::get) {
                    None => tr!("不限画质", "不限畫質", "No cap").to_owned(),
                    Some(h) => format!("{h}p"),
                });
                if prefs.audio_only {
                    summary_parts.push(tr!("只要音频", "只要音訊", "Audio only").to_owned());
                } else {
                    summary_parts.push(match prefs.web_preference {
                        WebPreference::Quality => {
                            tr!("画质优先", "畫質優先", "Best quality").to_owned()
                        }
                        WebPreference::Compatible => {
                            tr!("兼容优先", "相容優先", "Compatible").to_owned()
                        }
                    });
                }
            }
            summary_parts.push(folder_display);
            return div()
                .id("narrow-prefs-summary")
                .flex_none()
                .px(px(14.))
                .py(px(10.))
                .rounded(px(CONTAINER_RADIUS))
                .border_1()
                .border_color(theme::rule())
                .bg(theme::wash())
                .flex()
                .items_center()
                .gap(px(10.))
                .text_size(px(12.5))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(s) = &mut this.batch_stage {
                        s.narrow_prefs_open = true;
                        cx.notify();
                    }
                }))
                .child(div().flex_none().text_color(theme::ink_3()).child(tr!(
                    "批量偏好",
                    "批次偏好",
                    "Preferences"
                )))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme::ink())
                        .child(summary_parts.join(" · ")),
                )
                .child(div().flex_none().text_color(theme::ink_3()).child(tr!(
                    "展开 ›",
                    "展開 ›",
                    "Expand ›"
                )))
                .into_any_element();
        }

        let show_video = batch.shows_video_preferences();
        let preview_name = solen_app::preview_first_file_name(batch);
        let caps: &[(Option<u32>, &'static str)] = &[
            (None, tr!("不限", "不限", "No limit")),
            (Some(2160), "2160p"),
            (Some(1080), "1080p"),
            (Some(720), "720p"),
            (Some(480), "480p"),
        ];

        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(12.))
            .when(single, |col| {
                col.p(px(12.))
                    .rounded(px(CONTAINER_RADIUS))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::wash())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(widgets::caption(tr!(
                                "批量偏好",
                                "批次偏好",
                                "Batch preferences"
                            )))
                            .child(
                                Button::new(
                                    "fold-narrow-prefs",
                                    tr!("收起", "收起", "Collapse"),
                                    ButtonKind::Text,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        if let Some(s) = &mut this.batch_stage {
                                            s.narrow_prefs_open = false;
                                            cx.notify();
                                        }
                                    },
                                )),
                            ),
                    )
            })
            .when(show_video, |col| {
                col.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_x(px(24.))
                        .gap_y(px(10.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(widgets::caption(tr!("画质上限", "畫質上限", "Max quality")))
                                .child(div().flex().flex_wrap().gap(px(6.)).children(
                                    caps.iter().copied().enumerate().map(|(i, (val, lbl))| {
                                        let target = val.and_then(NonZeroU32::new);
                                        let selected = prefs.max_height == target;
                                        widgets::chip(
                                            ("bcap", i),
                                            lbl,
                                            selected,
                                            Toward::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.commit_naming_template_if_dirty(batch_id, cx);
                                                let next =
                                                    this.tasks.read(cx).batch(batch_id).map(|b| {
                                                        let mut p = b.preferences.clone();
                                                        p.max_height = target;
                                                        p
                                                    });
                                                if let Some(p) = next {
                                                    this.tasks.update(cx, |tasks, cx| {
                                                        tasks
                                                            .set_batch_preferences(batch_id, p, cx);
                                                    });
                                                }
                                            }),
                                        )
                                    }),
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(widgets::caption(tr!("取向", "取向", "Preference")))
                                .child(
                                    div()
                                        .flex()
                                        .gap(px(6.))
                                        .child(widgets::chip(
                                            "bpref-q",
                                            tr!("画质优先", "畫質優先", "Best quality"),
                                            prefs.web_preference == WebPreference::Quality,
                                            Toward::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.commit_naming_template_if_dirty(batch_id, cx);
                                                let next =
                                                    this.tasks.read(cx).batch(batch_id).map(|b| {
                                                        let mut p = b.preferences.clone();
                                                        p.web_preference = WebPreference::Quality;
                                                        p
                                                    });
                                                if let Some(p) = next {
                                                    this.tasks.update(cx, |tasks, cx| {
                                                        tasks
                                                            .set_batch_preferences(batch_id, p, cx);
                                                    });
                                                }
                                            }),
                                        ))
                                        .child(widgets::chip(
                                            "bpref-c",
                                            tr!("兼容优先", "相容優先", "Compatible"),
                                            prefs.web_preference == WebPreference::Compatible,
                                            Toward::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.commit_naming_template_if_dirty(batch_id, cx);
                                                let next =
                                                    this.tasks.read(cx).batch(batch_id).map(|b| {
                                                        let mut p = b.preferences.clone();
                                                        p.web_preference =
                                                            WebPreference::Compatible;
                                                        p
                                                    });
                                                if let Some(p) = next {
                                                    this.tasks.update(cx, |tasks, cx| {
                                                        tasks
                                                            .set_batch_preferences(batch_id, p, cx);
                                                    });
                                                }
                                            }),
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(widgets::caption(tr!("只要音频", "只要音訊", "Audio only")))
                                .child(
                                    div()
                                        .flex()
                                        .gap(px(6.))
                                        .child(widgets::chip(
                                            "baudio-on",
                                            tr!("开", "開", "On"),
                                            prefs.audio_only,
                                            Toward::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.commit_naming_template_if_dirty(batch_id, cx);
                                                let next =
                                                    this.tasks.read(cx).batch(batch_id).map(|b| {
                                                        let mut p = b.preferences.clone();
                                                        p.audio_only = true;
                                                        p
                                                    });
                                                if let Some(p) = next {
                                                    this.tasks.update(cx, |tasks, cx| {
                                                        tasks
                                                            .set_batch_preferences(batch_id, p, cx);
                                                    });
                                                }
                                            }),
                                        ))
                                        .child(widgets::chip(
                                            "baudio-off",
                                            tr!("关", "關", "Off"),
                                            !prefs.audio_only,
                                            Toward::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.commit_naming_template_if_dirty(batch_id, cx);
                                                let next =
                                                    this.tasks.read(cx).batch(batch_id).map(|b| {
                                                        let mut p = b.preferences.clone();
                                                        p.audio_only = false;
                                                        p
                                                    });
                                                if let Some(p) = next {
                                                    this.tasks.update(cx, |tasks, cx| {
                                                        tasks
                                                            .set_batch_preferences(batch_id, p, cx);
                                                    });
                                                }
                                            }),
                                        )),
                                ),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_end()
                    .gap_x(px(24.))
                    .gap_y(px(10.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(widgets::caption(tr!("保存到", "儲存到", "Save to")))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(widgets::field(folder_display).max_w(px(240.)))
                                    .child(
                                        Button::new(
                                            "batch-pick-folder",
                                            tr!("更改", "更改", "Change"),
                                            ButtonKind::Secondary,
                                        )
                                        .size(Size::Small)
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.pick_batch_folder(batch_id, window, cx);
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(220.))
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(widgets::caption(tr!("命名", "命名", "Naming")))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.))
                                    .child(
                                        widgets::input_frame()
                                            .w(px(176.))
                                            .h(px(34.))
                                            .child(Input::new(&st.naming_input).appearance(false)),
                                    )
                                    .when_some(preview_name, |line, name| {
                                        line.child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(px(12.))
                                                .text_color(theme::ink_3())
                                                .child(format!("→ {name}")),
                                        )
                                    })
                                    .when_some(
                                        batch.items.iter().find_map(|i| {
                                            i.url
                                                .as_ref()
                                                .and_then(|u| u.host_str())
                                                .map(str::to_ascii_lowercase)
                                        }),
                                        |line, primary_host| {
                                            line.child(
                                                Button::new(
                                                    "batch-save-rule",
                                                    tr!(
                                                        "存为站点规则",
                                                        "存為站點規則",
                                                        "Save site rule"
                                                    ),
                                                    ButtonKind::Text,
                                                )
                                                .size(Size::Small)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.commit_naming_template_if_dirty(
                                                        batch_id, cx,
                                                    );
                                                    let Some(current) =
                                                        this.tasks.read(cx).batch(batch_id)
                                                    else {
                                                        return;
                                                    };
                                                    let p = current.preferences.clone();
                                                    let existing_id = this
                                                        .tasks
                                                        .read(cx)
                                                        .batch_rules()
                                                        .into_iter()
                                                        .find(|r| {
                                                            r.host.as_deref()
                                                                == Some(primary_host.as_str())
                                                                && r.media_kind.is_none()
                                                                && r.extension.is_none()
                                                        })
                                                        .map_or(solen_app::BatchRuleId(0), |r| {
                                                            r.id
                                                        });
                                                    let rule = solen_app::BatchRule {
                                                        id: existing_id,
                                                        name: primary_host.clone(),
                                                        host: Some(primary_host.clone()),
                                                        media_kind: None,
                                                        extension: None,
                                                        max_height: Some(p.max_height),
                                                        web_preference: Some(p.web_preference),
                                                        audio_only: Some(p.audio_only),
                                                        subfolder: None,
                                                        auto_categorize: Some(p.auto_categorize),
                                                        naming_template: (!p
                                                            .naming_template
                                                            .trim()
                                                            .is_empty())
                                                        .then_some(p.naming_template),
                                                    };
                                                    this.tasks.update(cx, |tasks, cx| {
                                                        tasks.save_batch_rule(rule, cx);
                                                    });
                                                })),
                                            )
                                        },
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_preview_dropdown_overlay(
        &self,
        batch: &Batch,
        st: &BatchStageState,
        dd: PreviewDropdown,
        layout: Layout,
        top_y: f32,
        cx: &Context<Self>,
    ) -> AnyElement {
        let menu: AnyElement = match dd {
            PreviewDropdown::Kind => {
                let mut kinds: Vec<BatchMediaKind> = Vec::new();
                for item in &batch.items {
                    if !kinds.contains(&item.media_kind) {
                        kinds.push(item.media_kind);
                    }
                }
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(dropdown_option(
                        "dd-kind-all",
                        tr!("全部类型", "全部類型", "All types"),
                        st.kind_filter.is_none(),
                        cx.listener(|this, _, _, cx| {
                            if let Some(s) = &mut this.batch_stage {
                                s.kind_filter = None;
                                s.dropdown = None;
                                s.focused_index = 0;
                                cx.notify();
                            }
                        }),
                    ))
                    .children(kinds.into_iter().enumerate().map(|(i, k)| {
                        dropdown_option(
                            ("dd-kind", i),
                            media_kind_label(k),
                            st.kind_filter == Some(k),
                            cx.listener(move |this, _, _, cx| {
                                if let Some(s) = &mut this.batch_stage {
                                    s.kind_filter = Some(k);
                                    s.dropdown = None;
                                    s.focused_index = 0;
                                    cx.notify();
                                }
                            }),
                        )
                    }))
                    .into_any_element()
            }
            PreviewDropdown::Extension => {
                let mut exts = BTreeSet::new();
                for item in &batch.items {
                    if let Some(ext) = item_extension(item) {
                        exts.insert(ext);
                    }
                }
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(dropdown_option(
                        "dd-ext-all",
                        tr!("全部扩展名", "全部副檔名", "All extensions"),
                        st.ext_filter.is_none(),
                        cx.listener(|this, _, _, cx| {
                            if let Some(s) = &mut this.batch_stage {
                                s.ext_filter = None;
                                s.dropdown = None;
                                s.focused_index = 0;
                                cx.notify();
                            }
                        }),
                    ))
                    .children(exts.into_iter().enumerate().map(|(i, ext)| {
                        let selected = st.ext_filter.as_deref() == Some(ext.as_str());
                        let label = format!(".{ext}");
                        dropdown_option(
                            ("dd-ext", i),
                            label,
                            selected,
                            cx.listener(move |this, _, _, cx| {
                                if let Some(s) = &mut this.batch_stage {
                                    s.ext_filter = Some(ext.clone());
                                    s.dropdown = None;
                                    s.focused_index = 0;
                                    cx.notify();
                                }
                            }),
                        )
                    }))
                    .into_any_element()
            }
            PreviewDropdown::MinSize => div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(MinSizeFilter::ALL.into_iter().enumerate().map(|(i, f)| {
                    dropdown_option(
                        ("dd-sz", i),
                        f.label(),
                        st.min_size == f,
                        cx.listener(move |this, _, _, cx| {
                            if let Some(s) = &mut this.batch_stage {
                                s.min_size = f;
                                s.dropdown = None;
                                s.focused_index = 0;
                                cx.notify();
                            }
                        }),
                    )
                }))
                .into_any_element(),
        };

        let left_offset = match dd {
            PreviewDropdown::Kind => 0.,
            PreviewDropdown::Extension => 76.,
            PreviewDropdown::MinSize => 164.,
        };

        div()
            .id("batch-dd-backdrop")
            .occlude()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(s) = &mut this.batch_stage {
                    s.dropdown = None;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .id("batch-dd-panel")
                    .occlude()
                    .absolute()
                    .left(px(layout.left + left_offset))
                    .top(px(top_y + 142.))
                    .min_w(px(150.))
                    .p(px(6.))
                    .rounded(px(CONTAINER_RADIUS))
                    .bg(theme::bg())
                    .border_1()
                    .border_color(theme::outline())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(menu),
            )
            .into_any_element()
    }

    fn render_item_override_modal(
        &self,
        batch: &Batch,
        item: &BatchItem,
        input: &Entity<InputState>,
        layout: Layout,
        cx: &Context<Self>,
    ) -> AnyElement {
        let batch_id = batch.id;
        let item_id = item.id;
        let ov = &item.overrides;
        let show_video = item.media_kind.uses_video_preferences() || item.meta.has_video;

        let cap_choices: &[(Option<Option<u32>>, &'static str)] = &[
            (None, tr!("跟随批次", "跟隨批次", "Follow batch")),
            (Some(None), tr!("不限", "不限", "No limit")),
            (Some(Some(2160)), "2160p"),
            (Some(Some(1080)), "1080p"),
            (Some(Some(720)), "720p"),
            (Some(Some(480)), "480p"),
        ];

        let audio_choices: &[(Option<bool>, &'static str)] = &[
            (None, tr!("跟随批次", "跟隨批次", "Follow batch")),
            (Some(true), tr!("开", "開", "On")),
            (Some(false), tr!("关", "關", "Off")),
        ];

        div()
            .id("batch-override-backdrop")
            .occlude()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .on_click(cx.listener(|this, _, _, cx| {
                this.commit_override_custom_name(cx);
                if let Some(s) = &mut this.batch_stage {
                    s.override_editor = None;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .id("batch-override-panel")
                    .occlude()
                    .absolute()
                    .right(px(layout.margin() + 8.))
                    .top(px(TITLE_HEIGHT + 64.))
                    .max_h(px(layout.height - TITLE_HEIGHT - 90.))
                    .w(px(380_f32.min(layout.right - layout.left)))
                    .p(px(16.))
                    .rounded(px(CONTAINER_RADIUS))
                    .bg(theme::bg())
                    .border_1()
                    .border_color(theme::outline())
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .overflow_y_scrollbar()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(item.display_title()),
                            )
                            .when(!ov.is_empty(), |hdr| {
                                hdr.child(
                                    Button::new(
                                        "reset-item-override",
                                        tr!("恢复跟随批次", "恢復跟隨批次", "Reset to batch"),
                                        ButtonKind::Text,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(
                                        move |this, _, window, cx| {
                                            if let Some(s) = &mut this.batch_stage
                                                && let Some((_, inp, _)) = &s.override_editor
                                            {
                                                inp.update(cx, |i, cx| {
                                                    i.set_value(String::new(), window, cx)
                                                });
                                            }
                                            this.tasks.update(cx, |tasks, cx| {
                                                tasks.set_batch_item_override(
                                                    batch_id,
                                                    item_id,
                                                    BatchItemOverride::default(),
                                                    cx,
                                                );
                                            });
                                        },
                                    )),
                                )
                            }),
                    )
                    .when(show_video, |panel| {
                        panel
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.))
                                    .child(widgets::caption(tr!(
                                        "单条画质上限",
                                        "單條畫質上限",
                                        "Item max quality"
                                    )))
                                    .child(div().flex().flex_wrap().gap(px(6.)).children(
                                        cap_choices.iter().copied().enumerate().map(
                                            |(i, (val, lbl))| {
                                                let mapped = val
                                                    .map(|inner| inner.and_then(NonZeroU32::new));
                                                let selected = ov.max_height == mapped;
                                                widgets::chip(
                                                    ("iocap", i),
                                                    lbl,
                                                    selected,
                                                    Toward::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.commit_override_custom_name(cx);
                                                        let next = this
                                                            .tasks
                                                            .read(cx)
                                                            .batch(batch_id)
                                                            .and_then(|b| {
                                                                b.items
                                                                    .iter()
                                                                    .find(|x| x.id == item_id)
                                                            })
                                                            .map(|it| {
                                                                let mut next_ov =
                                                                    it.overrides.clone();
                                                                next_ov.max_height = mapped;
                                                                next_ov
                                                            });
                                                        if let Some(next_ov) = next {
                                                            this.tasks.update(cx, |tasks, cx| {
                                                                tasks.set_batch_item_override(
                                                                    batch_id, item_id, next_ov, cx,
                                                                );
                                                            });
                                                        }
                                                    }),
                                                )
                                            },
                                        ),
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.))
                                    .child(widgets::caption(tr!(
                                        "单条只要音频",
                                        "單條只要音訊",
                                        "Item audio only"
                                    )))
                                    .child(div().flex().gap(px(6.)).children(
                                        audio_choices.iter().copied().enumerate().map(
                                            |(i, (val, lbl))| {
                                                let selected = ov.audio_only == val;
                                                widgets::chip(
                                                    ("ioaud", i),
                                                    lbl,
                                                    selected,
                                                    Toward::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.commit_override_custom_name(cx);
                                                        let next = this
                                                            .tasks
                                                            .read(cx)
                                                            .batch(batch_id)
                                                            .and_then(|b| {
                                                                b.items
                                                                    .iter()
                                                                    .find(|x| x.id == item_id)
                                                            })
                                                            .map(|it| {
                                                                let mut next_ov =
                                                                    it.overrides.clone();
                                                                next_ov.audio_only = val;
                                                                next_ov
                                                            });
                                                        if let Some(next_ov) = next {
                                                            this.tasks.update(cx, |tasks, cx| {
                                                                tasks.set_batch_item_override(
                                                                    batch_id, item_id, next_ov, cx,
                                                                );
                                                            });
                                                        }
                                                    }),
                                                )
                                            },
                                        ),
                                    )),
                            )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(widgets::caption(tr!(
                                "单条文件名",
                                "單條檔案名稱",
                                "Custom file name"
                            )))
                            .child(
                                widgets::input_frame()
                                    .w_full()
                                    .h(px(34.))
                                    .child(Input::new(input).appearance(false)),
                            ),
                    )
                    .when(item.merged_lines.len() > 1, |panel| {
                        panel.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(widgets::caption(tr_format!(
                                    "已合并的 {} 条重复输入",
                                    "已合併的 {} 條重複輸入",
                                    "{} merged duplicate lines",
                                    item.merged_lines.len()
                                )))
                                .child(
                                    div()
                                        .max_h(px(96.))
                                        .p(px(8.))
                                        .rounded(px(8.))
                                        .bg(theme::sunken())
                                        .border_1()
                                        .border_color(theme::rule())
                                        .flex()
                                        .flex_col()
                                        .gap(px(3.))
                                        .overflow_y_scrollbar()
                                        .children(item.merged_lines.iter().map(|line| {
                                            widgets::mono(div())
                                                .text_size(px(11.))
                                                .text_color(theme::ink_2())
                                                .truncate()
                                                .child(line.clone())
                                        })),
                                ),
                        )
                    })
                    .child(
                        div().flex().justify_end().child(
                            Button::new(
                                "close-item-override",
                                tr!("完成", "完成", "Done"),
                                ButtonKind::Primary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.commit_override_custom_name(cx);
                                    if let Some(s) = &mut this.batch_stage {
                                        s.override_editor = None;
                                        cx.notify();
                                    }
                                },
                            )),
                        ),
                    ),
            )
            .into_any_element()
    }

    /// 已开始批次舞台：进行中（稿 B2）与部分失败按种类分组（稿 B3）及窄窗（稿 N2）。
    fn render_batch_active_stage(
        &self,
        batch: &Batch,
        layout: Layout,
        now: Instant,
        cx: &Context<Self>,
    ) -> Div {
        let Some(st) = self.batch_stage.as_ref().filter(|s| s.batch_id == batch.id) else {
            return div();
        };
        let batch_id = batch.id;
        let single = layout.single;
        let mini_radius = if single { 24. } else { 28. };
        let top_y = if single {
            BACK_TOP + 42.
        } else {
            TITLE_HEIGHT + 46.
        };

        let tasks = self.tasks.read(cx);
        let mut members: Vec<&Row> = tasks
            .rows()
            .iter()
            .filter(|r| r.task.batch_id == Some(batch_id))
            .collect();
        members.sort_by_key(|r| (r.task.queue_pos, r.task.id.0));

        let total = members.len();
        let mut done_cnt = 0usize;
        let mut running_cnt = 0usize;
        let mut queued_cnt = 0usize;
        let mut paused_cnt = 0usize;
        let mut waiting_cnt = 0usize;
        let mut failed_cnt = 0usize;
        let visible = active_items(st, members.iter().copied(), cx);
        let retryable = retryable_ids(&visible);
        let retryable_failed_cnt = retryable.len();
        let mut remaining = Some(Duration::ZERO);
        let mut total_rate = 0.0f64;
        let mut done_bytes = 0u64;
        let mut shares = Vec::new();
        let mut sum_history = [0.0f64; crate::rate::BARS];
        let mut total_active_dur = Duration::ZERO;

        for row in &members {
            total_active_dur += row.task.active;
            match &row.task.status {
                Status::Done => done_cnt += 1,
                Status::Running | Status::Preparing => {
                    running_cnt += 1;
                    total_rate += row.rate.bytes_per_second(now);
                    for (dst, src) in sum_history.iter_mut().zip(row.rate.history(now)) {
                        *dst += src;
                    }
                    if let Some(sh) = row.progress_share() {
                        shares.push(sh);
                    }
                }
                Status::Queued => queued_cnt += 1,
                Status::Paused => paused_cnt += 1,
                Status::Waiting(_) | Status::DiscardUnfinished => waiting_cnt += 1,
                Status::Failed(_) => failed_cnt += 1,
            }
            if row.task.status != Status::Done {
                remaining = remaining
                    .zip(super::multi::row_eta(row, now))
                    .map(|(a, b)| a.max(b));
            }
            if let Some(res) = &row.task.result {
                done_bytes += res.bytes;
            } else if let Some(a) = FileAmount::of(row) {
                done_bytes += a.bytes;
            } else if let Some(a) = Amount::of(row) {
                done_bytes += a.bytes;
            }
        }

        let avg_progress = if total == 0 {
            1.0
        } else {
            let partial: f32 = shares.iter().sum();
            ((done_cnt as f32 + partial) / total as f32).clamp(0.0, 1.0)
        };
        let b_group = batch_group(batch, &members);

        let disc_mode = match b_group {
            Group::Active => Mode::Downloading {
                progress: avg_progress.max(0.03),
                speed: total_rate,
            },
            Group::Queued => Mode::Queued {
                progress: avg_progress,
            },
            Group::Waiting => Mode::Failed {
                progress: (avg_progress > 0.0).then_some(avg_progress),
            },
            Group::Done => Mode::Done,
            Group::Paused => Mode::Paused {
                progress: avg_progress,
            },
            Group::LiveSentinel => unreachable!("批次不会进入等待开播分组"),
        };
        let disc = stage::disc(
            point(px(layout.left + mini_radius), px(top_y + mini_radius)),
            mini_radius,
            disc_mode,
            div(),
            cx,
        );

        let folder_display = {
            let base = format::path(&batch.preferences.folder, self.home.as_deref());
            if batch.preferences.auto_categorize && tasks.settings().categorize {
                tr_format!("{base} · 按类型", "{base} · 依類型", "{base} · By type")
            } else {
                base
            }
        };
        let subtitle = if b_group == Group::Waiting && failed_cnt > 0 {
            tr_format!(
                "{done_cnt} 项已完成，{failed_cnt} 项失败 · 保存到 {folder_display}",
                "{done_cnt} 項已完成，{failed_cnt} 項失敗 · 儲存到 {folder_display}",
                "{done_cnt} completed, {failed_cnt} failed · Save to {folder_display}"
            )
        } else if let Some(started) = batch.started_at.and_then(|s| clock::local(s, "%H:%M")) {
            tr_format!(
                "{started} 开始 · 保存到 {folder_display}",
                "{started} 開始 · 儲存到 {folder_display}",
                "Started {started} · Save to {folder_display}"
            )
        } else {
            tr_format!(
                "保存到 {folder_display}",
                "儲存到 {folder_display}",
                "Save to {folder_display}"
            )
        };

        // 4 格读数（窄窗 2 列，宽窗 4 列；停下/部分失败态切为稿 B3 读数）
        let stat_cols = if single { 2 } else { 4 };
        let stats_el = if running_cnt == 0 && queued_cnt == 0 && paused_cnt == 0 && failed_cnt > 0 {
            let (dl_v, dl_u) = split_bytes_pair(done_bytes);
            let elapsed = batch
                .started_at
                .map(|s| Duration::from_secs((clock::unix_now() - s).max(0) as u64))
                .unwrap_or(total_active_dur);
            widgets::stats(
                vec![
                    Stat::new(tr!("完成", "完成", "Completed"), done_cnt.to_string())
                        .unit(format!("/ {total}")),
                    if done_bytes > 0 {
                        Stat::new(tr!("已下", "已下", "Downloaded"), dl_v).unit(dl_u)
                    } else {
                        Stat::new(tr!("已下", "已下", "Downloaded"), "0").unit("B")
                    },
                    Stat::new(tr!("失败", "失敗", "Failed"), failed_cnt.to_string())
                        .unit(tr!("项", "項", "items")),
                    Stat::new(tr!("用时", "耗時", "Elapsed"), format::duration(elapsed)),
                ],
                stat_cols,
            )
        } else {
            let pct = (avg_progress * 100.0).round() as u32;
            let eta = remaining.filter(|eta| !eta.is_zero()).map(format::duration);
            let has_limitable = running_cnt > 0 || queued_cnt > 0 || paused_cnt > 0;
            let speed_stat = if total_rate > 0.0 {
                let (sv, su) = split_bytes_pair(total_rate as u64);
                Stat::new(tr!("速度", "速度", "Speed"), sv)
                    .unit(format!("{su}/s"))
                    .speed_limit(tasks.settings().download_limit)
                    .history(sum_history.to_vec())
            } else if has_limitable {
                Stat::new(tr!("速度", "速度", "Speed"), "—")
                    .speed_limit(tasks.settings().download_limit)
            } else {
                Stat::new(tr!("速度", "速度", "Speed"), "—")
            };
            widgets::stats_with_limit(
                vec![
                    Stat::new(tr!("进度", "進度", "Progress"), pct.to_string()).unit("%"),
                    speed_stat,
                    Stat::new(
                        tr!("剩余", "剩餘", "Time left"),
                        eta.unwrap_or_else(|| "—".to_owned()),
                    ),
                    Stat::new(tr!("完成", "完成", "Completed"), done_cnt.to_string())
                        .unit(format!("/ {total}")),
                ],
                stat_cols,
                cx.listener(|this, _, window, cx| {
                    this.toggle_global_speed_popover(window, cx);
                }),
            )
        };

        // 状态分类标签栏
        let active_tabs_spec: &[(ActiveTab, &'static str, usize, bool)] = &[
            (ActiveTab::All, tr!("全部", "全部", "All"), total, false),
            (
                ActiveTab::Waiting,
                tr!("等你", "等你", "Waiting"),
                waiting_cnt,
                true,
            ),
            (
                ActiveTab::Running,
                tr!("下载中", "下載中", "Active"),
                running_cnt,
                false,
            ),
            (
                ActiveTab::Queued,
                tr!("排队", "排隊", "Queued"),
                queued_cnt,
                false,
            ),
            (
                ActiveTab::Done,
                tr!("完成", "完成", "Completed"),
                done_cnt,
                false,
            ),
            (
                ActiveTab::Failed,
                tr!("失败", "失敗", "Failed"),
                failed_cnt,
                true,
            ),
        ];

        let tabs_bar = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .id("batch-active-tabs")
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .overflow_x_scrollbar()
                    .children(
                        active_tabs_spec
                            .iter()
                            .copied()
                            .filter(|(t, _, cnt, _)| *t == ActiveTab::All || *cnt > 0)
                            .map(|(tab, lbl, cnt, warn)| {
                                render_tab_pill(
                                    ("atab", tab as usize),
                                    lbl,
                                    cnt,
                                    st.active_tab == tab,
                                    warn,
                                    cx.listener(move |this, _, _, cx| {
                                        if let Some(s) = &mut this.batch_stage {
                                            s.active_tab = tab;
                                            cx.notify();
                                        }
                                    }),
                                )
                            }),
                    ),
            )
            .when(st.active_search_open, |bar| {
                bar.child(
                    div()
                        .w(px(176.))
                        .h(px(30.))
                        .px(px(10.))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .rounded(px(8.))
                        .bg(theme::sunken())
                        .border_1()
                        .border_color(theme::rule())
                        .child(
                            Icon::new(IconName::Search)
                                .size(px(12.5))
                                .text_color(theme::ink_3()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.))
                                .child(Input::new(&st.search_input).appearance(false)),
                        ),
                )
            })
            .child(
                div()
                    .id("toggle-active-batch-search")
                    .size(px(30.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if st.active_search_open {
                        theme::outline()
                    } else {
                        theme::rule()
                    })
                    .bg(theme::wash())
                    .text_color(theme::ink_2())
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(s) = &mut this.batch_stage {
                            s.active_search_open = !s.active_search_open;
                            if s.active_search_open {
                                s.search_input.update(cx, |inp, cx| inp.focus(window, cx));
                            } else {
                                s.search_input
                                    .update(cx, |inp, cx| inp.set_value(String::new(), window, cx));
                            }
                            cx.notify();
                        }
                    }))
                    .child(Icon::new(IconName::Search).size(px(13.5))),
            );

        // 条目表格（在「失败」标签下按 FailureKind 分组渲染组标题与组操作按钮，稿 B3）
        let table = self.render_active_items_table(batch, st, visible, single, now, cx);

        // 收集最近两条批次子任务信号
        let mut recent_signals: Vec<(String, String, bool)> = Vec::new();
        for row in &members {
            if let Some(sig) = row.signals.last() {
                recent_signals.push((
                    sig.at.clone().unwrap_or_else(|| "—".to_owned()),
                    format!("{} · {}", sig.message.text(), row.task.spec.title),
                    sig.level != Level::Info,
                ));
            }
        }
        recent_signals.sort_by(|a, b| b.0.cmp(&a.0));
        let rec_lines: Vec<Line> = recent_signals
            .into_iter()
            .take(2)
            .map(|(at, text, warn)| Line {
                at: at.into(),
                text: text.into(),
                repeat: 1,
                warn,
            })
            .collect();

        // 底部整批操作按钮
        let discard_btn = Button::new(
            "batch-discard-active",
            tr!("放弃整批…", "放棄整批…", "Discard batch…"),
            ButtonKind::Text,
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            this.request_batch_discard(batch_id, BatchDiscard::All, window, cx);
        }));

        let save_folder = batch.preferences.folder.clone();

        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .child(self.stage_ground(layout))
            .when(single, |el| {
                el.child(self.render_batch_back_to_list(batch_id, layout.left, cx))
            })
            .when(!single, |el| {
                el.child(self.back_to_home_button(layout.left, TITLE_HEIGHT + 12., cx))
            })
            .child(disc)
            .child(
                div()
                    .absolute()
                    .left(px(layout.left))
                    .right(px(layout.margin()))
                    .top(px(top_y))
                    .bottom(px(if single { 16. } else { 24. }))
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .child(self.render_batch_header(batch, subtitle, mini_radius, cx))
                    .child(stats_el)
                    .child(tabs_bar)
                    .child(table)
                    .child(div().flex_none().h(px(1.)).bg(theme::rule()))
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(16.))
                            .child(if !single && !rec_lines.is_empty() {
                                widgets::record("batch-active-rec", rec_lines)
                                    .flex_1()
                                    .min_w_0()
                                    .into_any_element()
                            } else {
                                div().flex_1().into_any_element()
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(discard_btn)
                                    .when(running_cnt + queued_cnt > 0, |bar| {
                                        bar.child(
                                            Button::new(
                                                "batch-pause-all",
                                                tr!("暂停整批", "暫停整批", "Pause batch"),
                                                ButtonKind::Secondary,
                                            )
                                            .on_click(
                                                cx.listener(move |this, _, window, cx| {
                                                    this.request_batch_pause(batch_id, window, cx);
                                                }),
                                            ),
                                        )
                                    })
                                    .when(paused_cnt > 0 && running_cnt + queued_cnt == 0, |bar| {
                                        bar.child(
                                            Button::new(
                                                "batch-resume-all",
                                                tr!("继续整批", "繼續整批", "Resume batch"),
                                                ButtonKind::Secondary,
                                            )
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.tasks.update(cx, |tasks, cx| {
                                                        tasks.resume_batch(batch_id, cx);
                                                    });
                                                }),
                                            ),
                                        )
                                    })
                                    .when(queued_cnt > 0, |bar| {
                                        bar.child(
                                            Button::new(
                                                "batch-move-front",
                                                tr!("移到最前", "移到最前", "Move to front"),
                                                ButtonKind::Secondary,
                                            )
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.tasks.update(cx, |tasks, cx| {
                                                        tasks.move_batch_to_front(batch_id, cx);
                                                    });
                                                }),
                                            ),
                                        )
                                    })
                                    .when(running_cnt + queued_cnt == 0 && done_cnt > 0, |bar| {
                                        let dir = save_folder.clone();
                                        bar.child(
                                            Button::new(
                                                "batch-open-folder",
                                                tr!("打开保存目录", "開啟儲存目錄", "Open folder"),
                                                if retryable_failed_cnt > 0 {
                                                    ButtonKind::Secondary
                                                } else {
                                                    ButtonKind::Primary
                                                },
                                            )
                                            .on_click(
                                                move |_, _, cx| {
                                                    cx.open_with_system(&dir);
                                                },
                                            ),
                                        )
                                    })
                                    .when(retryable_failed_cnt > 0, |bar| {
                                        bar.child(
                                            Button::new(
                                                "batch-retry-failed",
                                                tr_format!(
                                                    "只重试失败项 · {retryable_failed_cnt}",
                                                    "只重試失敗項 · {retryable_failed_cnt}",
                                                    "Retry failed · {retryable_failed_cnt}"
                                                ),
                                                ButtonKind::Primary,
                                            )
                                            .size(Size::Large)
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.tasks.update(cx, |tasks, cx| {
                                                        tasks.retry_batch_failed(
                                                            batch_id, None, &retryable, cx,
                                                        );
                                                    });
                                                }),
                                            ),
                                        )
                                    }),
                            ),
                    ),
            )
            .children(
                st.confirm_discard
                    .as_ref()
                    .map(|scope| self.render_batch_discard(batch, scope, &members, layout, cx)),
            )
    }

    fn request_batch_discard(
        &mut self,
        batch_id: BatchId,
        scope: BatchDiscard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(st) = &mut self.batch_stage
            && st.batch_id == batch_id
        {
            st.confirm_discard = Some(scope);
            self.question_focus.focus(window, cx);
            cx.notify();
        }
    }

    fn render_batch_discard(
        &self,
        batch: &Batch,
        scope: &BatchDiscard,
        members: &[&Row],
        layout: Layout,
        cx: &Context<Self>,
    ) -> AnyElement {
        let batch_id = batch.id;
        let targets: Vec<_> = members
            .iter()
            .copied()
            .filter(|row| match scope {
                BatchDiscard::Preview => false,
                BatchDiscard::All => true,
                BatchDiscard::Failed { kind, ids } => {
                    ids.contains(&row.task.id)
                        && row.idle()
                        && !row.logging_in()
                        && matches!(&row.task.status, Status::Failed(f) if f.kind == *kind)
                }
            })
            .collect();
        let preview = matches!(scope, BatchDiscard::Preview);
        let count = if preview {
            batch.items.len()
        } else {
            targets.len()
        };
        let (title, detail) = match scope {
            BatchDiscard::Preview => (
                tr_format!(
                    "移除这 {count} 项预览？",
                    "移除這 {count} 項預覽？",
                    "Remove {count} preview items?"
                ),
                tr!(
                    "将清除本批次的勾选和命名设置，已保存的文件不受影响。",
                    "將清除本批次的勾選和命名設定，已儲存的檔案不受影響。",
                    "Selection and naming settings for this batch will be lost. Saved files will be kept."
                ),
            ),
            BatchDiscard::All => (
                tr_format!(
                    "放弃整批 {count} 项？",
                    "放棄整批 {count} 項？",
                    "Discard all {count} items?"
                ),
                tr!(
                    "将移除整批记录，删除未完成任务已下载的内容。已完成的文件会保留。",
                    "將移除整批記錄，刪除未完成任務已下載的內容。已完成的檔案會保留。",
                    "All records and unfinished downloads will be removed. Completed files will be kept."
                ),
            ),
            BatchDiscard::Failed { .. } => (
                tr_format!(
                    "放弃这 {count} 个失败任务？",
                    "放棄這 {count} 個失敗任務？",
                    "Discard {count} failed tasks?"
                ),
                tr!(
                    "将删除以下任务的记录和已下载的内容，无法撤销。",
                    "將刪除以下任務的記錄和已下載的內容，無法復原。",
                    "These records and their downloaded data will be deleted permanently."
                ),
            ),
        };
        let ids: Vec<TaskId> = targets.iter().map(|r| r.task.id).collect();
        let labels: Vec<String> = if preview {
            batch.items.iter().map(BatchItem::display_title).collect()
        } else {
            targets
                .iter()
                .map(|r| {
                    if r.task.status == Status::Done {
                        tr_format!(
                            "{} · 保留文件",
                            "{} · 保留檔案",
                            "{} · Keep file",
                            r.task.spec.title
                        )
                    } else {
                        r.task.spec.title.clone()
                    }
                })
                .collect()
        };
        let cancel = cx.listener(|this, _, window, cx| {
            if let Some(st) = &mut this.batch_stage {
                st.confirm_discard = None;
                this.stage_focus.focus(window, cx);
                cx.notify();
            }
        });
        let confirm = cx.listener(move |this, _, window, cx| {
            let Some(scope) = this
                .batch_stage
                .as_mut()
                .filter(|st| st.batch_id == batch_id)
                .and_then(|st| st.confirm_discard.take())
            else {
                return;
            };
            this.stage_focus.focus(window, cx);
            match scope {
                BatchDiscard::Preview => {
                    if let Err(error) = this.tasks.read(cx).service().discard_preview(batch_id) {
                        this.tell(crate::i18n::error(&error), cx);
                    }
                }
                BatchDiscard::All => this
                    .tasks
                    .update(cx, |tasks, cx| tasks.discard_batch(batch_id, cx)),
                BatchDiscard::Failed { kind, .. } => this.tasks.update(cx, |tasks, cx| {
                    tasks.discard_batch_failed_group(batch_id, kind, ids.clone(), cx)
                }),
            }
            cx.notify();
        });
        self.batch_dialog(
            layout,
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(theme::ink_2())
                        .child(detail),
                )
                .child(
                    uniform_list("batch-discard-items", count, move |range, _, _| {
                        range
                            .map(|i| {
                                div()
                                    .h(px(26.))
                                    .text_size(px(12.5))
                                    .truncate()
                                    .child(labels[i].clone())
                            })
                            .collect()
                    })
                    .h(px(26. * count.min(6) as f32))
                    .w_full(),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            Button::new(
                                "batch-discard-cancel",
                                tr!("取消", "取消", "Cancel"),
                                ButtonKind::Secondary,
                            )
                            .on_click(cancel),
                        )
                        .child(
                            Button::new(
                                "batch-discard-confirm",
                                if preview {
                                    tr!("移除预览", "移除預覽", "Remove preview")
                                } else {
                                    tr!("确认放弃", "確認放棄", "Discard")
                                },
                                ButtonKind::Warn,
                            )
                            .disabled(count == 0)
                            .on_click(confirm),
                        ),
                ),
        )
    }

    fn batch_dialog(&self, layout: Layout, content: Div) -> AnyElement {
        div()
            .id("batch-dialog-backdrop")
            .occlude()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(theme::alpha(gpui_kit::black(), 0.62))
            .child(
                div()
                    .id("batch-dialog-panel")
                    .occlude()
                    .absolute()
                    .left(px(layout.left))
                    .right(px(layout.margin()))
                    .top(px(TITLE_HEIGHT))
                    .bottom_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .w(px(420_f32.min(layout.right - layout.left)))
                            .p(px(20.))
                            .rounded(px(CONTAINER_RADIUS))
                            .bg(theme::bg())
                            .border_1()
                            .border_color(theme::outline())
                            .child(content),
                    )
                    .focus_trap("batch-dialog-trap", &self.question_focus),
            )
            .into_any_element()
    }

    fn render_active_items_table(
        &self,
        batch: &Batch,
        st: &BatchStageState,
        mut filtered: Vec<&Row>,
        single: bool,
        now: Instant,
        cx: &Context<Self>,
    ) -> Div {
        let batch_id = batch.id;
        let tasks = self.tasks.read(cx);
        // 在「全部」视图下把需要用户处理的项置顶（与稿 B2 一致：等你 -> 失败 -> 下载中 -> 排队 -> 暂停 -> 完成）
        if st.active_tab == ActiveTab::All {
            filtered.sort_by_key(|row| {
                let rank = match &row.task.status {
                    Status::Waiting(_) | Status::DiscardUnfinished => 0,
                    Status::Failed(_) => 1,
                    Status::Running | Status::Preparing => 2,
                    Status::Queued => 3,
                    Status::Paused => 4,
                    Status::Done => 5,
                };
                (rank, row.task.queue_pos, row.task.id.0)
            });
        }

        let mut lines: Vec<ActiveVirtualRow> = Vec::new();
        if st.active_tab == ActiveTab::Failed {
            // 按 FailureKind 分组（稿 B3）
            let mut groups: Vec<(FailureKind, Vec<&Row>)> = Vec::new();
            for row in &filtered {
                if let Status::Failed(f) = &row.task.status {
                    if let Some((_, bucket)) = groups.iter_mut().find(|(k, _)| *k == f.kind) {
                        bucket.push(row);
                    } else {
                        groups.push((f.kind, vec![row]));
                    }
                }
            }
            for (kind, bucket) in groups {
                let f_txt = format::failure(kind);
                let cnt = bucket.len();
                let header_title = if !kind.retry_helps() && !kind.headers_likely_missing() {
                    tr_format!(
                        "{} · {cnt} 项 · 再试也一样",
                        "{} · {cnt} 項 · 再試也一樣",
                        "{} · {cnt} · Retrying will not help",
                        f_txt.short
                    )
                } else {
                    tr_format!(
                        "{} · {cnt} 项 · {}",
                        "{} · {cnt} 項 · {}",
                        "{} · {cnt} · {}",
                        f_txt.short,
                        f_txt.reason
                    )
                };
                let action = if kind == FailureKind::Plugin {
                    let mut plugin_ids: Vec<&str> = Vec::new();
                    for r in &bucket {
                        if let Some(web) = r.task.spec.web()
                            && !plugin_ids.contains(&web.plugin.as_str())
                        {
                            plugin_ids.push(web.plugin.as_str());
                        }
                    }
                    let label = if plugin_ids.len() == 1 {
                        let pid = plugin_ids[0];
                        let found = tasks
                            .service()
                            .plugins()
                            .into_iter()
                            .find(|info| info.id == pid);
                        match found {
                            Some(info) => tr_format!(
                                "重装 {} 并重试",
                                "重裝 {} 並重試",
                                "Reinstall {} & retry",
                                crate::i18n::plugin(&info.name, &info.name_i18n)
                            ),
                            None => tr_format!(
                                "安装 {pid} 并重试",
                                "安裝 {pid} 並重試",
                                "Install {pid} & retry"
                            ),
                        }
                    } else {
                        tr!(
                            "重装插件并重试",
                            "重裝外掛並重試",
                            "Reinstall plugins & retry"
                        )
                        .to_owned()
                    };
                    FailedGroupAction::InstallPlugin(label)
                } else if kind.headers_likely_missing() {
                    FailedGroupAction::PasteCurl
                } else if kind.retry_helps() {
                    FailedGroupAction::Retry
                } else {
                    FailedGroupAction::Discard
                };
                lines.push(ActiveVirtualRow::FailureHeader {
                    title: header_title,
                    kind,
                    ids: bucket.iter().map(|row| row.task.id).collect(),
                    action,
                });
                for row in bucket {
                    lines.push(ActiveVirtualRow::Item(build_active_row_data(
                        row, tasks, now, true,
                    )));
                }
            }
        } else {
            for row in filtered {
                lines.push(ActiveVirtualRow::Item(build_active_row_data(
                    row, tasks, now, false,
                )));
            }
        }

        let header = div()
            .h(px(34.))
            .px(px(12.))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .border_b_1()
            .border_color(theme::rule())
            .text_size(px(11.5))
            .text_color(theme::ink_3())
            .child(div().w(px(18.)).flex_none())
            .child(div().flex_1().child(tr!("名称", "名稱", "Name")))
            .child(
                div()
                    .w(px(if single { 130. } else { 184. }))
                    .flex_none()
                    .child(if st.active_tab == ActiveTab::Failed {
                        tr!("原因", "原因", "Reason")
                    } else {
                        tr!("状态", "狀態", "Status")
                    }),
            )
            .when(!single, |hdr| {
                hdr.child(
                    div()
                        .w(px(86.))
                        .flex_none()
                        .text_right()
                        .child(tr!("大小", "大小", "Size")),
                )
                .child(div().w(px(94.)).flex_none().text_right().child(tr!(
                    "速度 / 操作",
                    "速度 / 操作",
                    "Speed / Action"
                )))
            });

        let count = lines.len();
        let rows_rc = Rc::new(lines);
        let shell = cx.entity().downgrade();

        let body: AnyElement = if count == 0 {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(theme::ink_3())
                .child(tr!(
                    "此分类下没有任务",
                    "此分類下沒有任務",
                    "No tasks in this tab"
                ))
                .into_any_element()
        } else {
            uniform_list("batch-active-list", count, move |range, _, _| {
                range
                    .map(|idx| match &rows_rc[idx] {
                        ActiveVirtualRow::FailureHeader {
                            title,
                            action,
                            kind,
                            ids,
                        } => {
                            let kind = *kind;
                            let ids = ids.clone();
                            let shell_act = shell.clone();
                            let action = action.clone();
                            let btn_label = match &action {
                                FailedGroupAction::PasteCurl => tr!(
                                    "粘贴 curl 并重试",
                                    "貼上 curl 並重試",
                                    "Paste cURL & retry"
                                )
                                .to_owned(),
                                FailedGroupAction::InstallPlugin(label) => label.clone(),
                                FailedGroupAction::Retry => tr!("重试", "重試", "Retry").to_owned(),
                                FailedGroupAction::Discard => {
                                    let n = ids.len();
                                    tr_format!("放弃这 {n} 项", "放棄這 {n} 項", "Discard {n}")
                                }
                            };
                            div()
                                .id(("fgrp", idx))
                                .w_full()
                                .h(px(40.))
                                .px(px(12.))
                                .flex()
                                .items_center()
                                .gap(px(10.))
                                .bg(theme::alpha(theme::warn(), 0.07))
                                .border_b_1()
                                .border_color(theme::alpha(theme::warn(), 0.18))
                                .child(render_mini_ring(MiniRing::Needs))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::warn())
                                        .child(title.clone()),
                                )
                                .child(
                                    Button::new(
                                        ("fgrp-btn", idx),
                                        btn_label,
                                        ButtonKind::Secondary,
                                    )
                                    .size(Size::Small)
                                    .on_click(
                                        move |_, window, cx| {
                                            let _ = shell_act.update(cx, |this, cx| match action {
                                                FailedGroupAction::PasteCurl => {
                                                    let clip = cx
                                                        .read_from_clipboard()
                                                        .and_then(|i| i.text());
                                                    match clip {
                                                        Some(txt) if !txt.trim().is_empty() => {
                                                            crate::clipboard::mark_consumed(&txt);
                                                            this.tasks.update(cx, |tasks, cx| {
                                                                tasks.apply_curl_to_batch_failed(
                                                                    batch_id, kind, &ids, &txt, cx,
                                                                );
                                                            });
                                                        }
                                                        _ => this.tell(
                                                            tr!(
                                                                "剪贴板中没有 cURL 命令",
                                                                "剪貼簿中沒有 cURL 指令",
                                                                "No cURL command on clipboard"
                                                            )
                                                            .to_owned(),
                                                            cx,
                                                        ),
                                                    }
                                                }
                                                FailedGroupAction::InstallPlugin(_) => {
                                                    this.tasks.update(cx, |tasks, cx| {
                                                        tasks.reinstall_batch_failed_plugins(
                                                            batch_id, &ids, cx,
                                                        );
                                                    });
                                                }
                                                FailedGroupAction::Retry => {
                                                    this.tasks.update(cx, |tasks, cx| {
                                                        tasks.retry_batch_failed(
                                                            batch_id,
                                                            Some(kind),
                                                            &ids,
                                                            cx,
                                                        );
                                                    });
                                                }
                                                FailedGroupAction::Discard => {
                                                    this.request_batch_discard(
                                                        batch_id,
                                                        BatchDiscard::Failed {
                                                            kind,
                                                            ids: ids.iter().copied().collect(),
                                                        },
                                                        window,
                                                        cx,
                                                    );
                                                }
                                            });
                                        },
                                    ),
                                )
                        }
                        ActiveVirtualRow::Item(data) => {
                            let tid = data.task_id;
                            let shell_row = shell.clone();
                            let shell_btn = shell.clone();
                            let inline_act = data.inline_action;

                            div()
                                .id(("aitem", tid.0 as u64))
                                .w_full()
                                .h(px(44.))
                                .px(px(12.))
                                .flex()
                                .items_center()
                                .gap(px(10.))
                                .border_b_1()
                                .border_color(theme::alpha(theme::ink(), 0.06))
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::wash()))
                                .on_click(move |_, _, cx| {
                                    let _ = shell_row.update(cx, |this, cx| {
                                        this.list.update(cx, |list, cx| {
                                            list.drill_into_task(tid, batch_id, cx);
                                        });
                                    });
                                })
                                .child(
                                    div()
                                        .w(px(18.))
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .children(
                                            (!data.in_failed_group)
                                                .then(|| render_mini_ring(data.ring)),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap(px(1.))
                                        .child(
                                            div()
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .truncate()
                                                .child(data.title.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(theme::ink_3())
                                                .truncate()
                                                .child(if single {
                                                    format!("{} · {}", data.sub, data.size_text)
                                                } else {
                                                    data.sub.clone()
                                                }),
                                        ),
                                )
                                .child(
                                    div()
                                        .w(px(if single { 130. } else { 184. }))
                                        .flex_none()
                                        .truncate()
                                        .text_size(px(12.))
                                        .text_color(if data.warn {
                                            theme::warn()
                                        } else {
                                            theme::ink_2()
                                        })
                                        .child(data.status_text.clone()),
                                )
                                .when(!single, |row_el| {
                                    row_el
                                        .child(
                                            div()
                                                .w(px(86.))
                                                .flex_none()
                                                .text_right()
                                                .truncate()
                                                .text_size(px(12.))
                                                .text_color(theme::ink_2())
                                                .child(data.size_text.clone()),
                                        )
                                        .child(
                                            div()
                                                .w(px(94.))
                                                .flex_none()
                                                .flex()
                                                .justify_end()
                                                .child(match inline_act {
                                                    Some(InlineAct::Retry) => Button::new(
                                                        ("abtn", tid.0 as u64),
                                                        tr!("重试", "重試", "Retry"),
                                                        ButtonKind::Secondary,
                                                    )
                                                    .size(Size::Small)
                                                    .on_click(move |_, _, cx| {
                                                        cx.stop_propagation();
                                                        let _ = shell_btn.update(cx, |this, cx| {
                                                            this.tasks.update(cx, |tasks, cx| {
                                                                let _ = tasks.resume(tid, cx);
                                                            });
                                                        });
                                                    })
                                                    .into_any_element(),
                                                    Some(InlineAct::Drill(label)) => Button::new(
                                                        ("abtn", tid.0 as u64),
                                                        label,
                                                        ButtonKind::Warn,
                                                    )
                                                    .size(Size::Small)
                                                    .on_click(move |_, _, cx| {
                                                        cx.stop_propagation();
                                                        let _ = shell_btn.update(cx, |this, cx| {
                                                            this.list.update(cx, |list, cx| {
                                                                list.drill_into_task(
                                                                    tid, batch_id, cx,
                                                                );
                                                            });
                                                        });
                                                    })
                                                    .into_any_element(),
                                                    None => div()
                                                        .text_size(px(12.))
                                                        .text_color(theme::ink_2())
                                                        .truncate()
                                                        .child(data.right_text.clone())
                                                        .into_any_element(),
                                                }),
                                        )
                                })
                        }
                    })
                    .collect()
            })
            .track_scroll(&st.active_scroll)
            .size_full()
            .into_any_element()
        };

        div()
            .flex_1()
            .min_h(px(140.))
            .flex()
            .flex_col()
            .rounded(px(CONTROL_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::sunken())
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(body)
                    .vertical_scrollbar(&st.active_scroll),
            )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TriCheck {
    Off,
    Mid,
    All,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Normal,
    Accent,
    Warn,
    Muted,
}

struct PreviewRowData {
    item_id: BatchItemId,
    title: String,
    sub: String,
    narrow_sub: String,
    kind_text: String,
    size_text: String,
    status_text: String,
    status_tone: Tone,
    checked: bool,
    can_check: bool,
    can_override: bool,
    can_correct: bool,
    has_overrides: bool,
    existing_task: Option<TaskId>,
}

#[derive(Clone)]
enum FailedGroupAction {
    PasteCurl,
    InstallPlugin(String),
    Retry,
    Discard,
}

#[derive(Clone, Copy)]
enum InlineAct {
    Drill(&'static str),
    Retry,
}

#[derive(Clone, Copy)]
enum MiniRing {
    Preparing,
    Needs,
    Queued,
    Progress(f32, Hsla),
    Done,
}

struct ActiveRowData {
    task_id: TaskId,
    title: String,
    sub: String,
    status_text: String,
    size_text: String,
    right_text: String,
    inline_action: Option<InlineAct>,
    ring: MiniRing,
    warn: bool,
    in_failed_group: bool,
}

enum ActiveVirtualRow {
    FailureHeader {
        title: String,
        kind: FailureKind,
        ids: Vec<TaskId>,
        action: FailedGroupAction,
    },
    Item(ActiveRowData),
}

fn checkable_ids(batch: &Batch, indices: &[usize]) -> Vec<BatchItemId> {
    indices
        .iter()
        .filter_map(|&idx| {
            let item = &batch.items[idx];
            item.can_check().then_some(item.id)
        })
        .collect()
}

fn active_items<'a>(
    st: &BatchStageState,
    rows: impl Iterator<Item = &'a Row>,
    cx: &gpui_kit::App,
) -> Vec<&'a Row> {
    let query = st.search_input.read(cx).value().trim().to_lowercase();

    rows.filter(|row| {
        let tab_ok = match st.active_tab {
            ActiveTab::All => true,
            ActiveTab::Waiting => {
                matches!(
                    row.task.status,
                    Status::Waiting(_) | Status::DiscardUnfinished
                )
            }
            ActiveTab::Running => {
                matches!(row.task.status, Status::Running | Status::Preparing)
            }
            ActiveTab::Queued => row.task.status == Status::Queued,
            ActiveTab::Done => row.task.status == Status::Done,
            ActiveTab::Failed => matches!(row.task.status, Status::Failed(_)),
        };
        row.task.batch_id == Some(st.batch_id)
            && tab_ok
            && (query.is_empty()
                || row.task.spec.title.to_lowercase().contains(&query)
                || row.file_name.to_lowercase().contains(&query)
                || format::source(&row.task.spec.url)
                    .to_lowercase()
                    .contains(&query))
    })
    .collect()
}

fn retryable_ids(rows: &[&Row]) -> Vec<TaskId> {
    rows.iter()
        .filter(|r| {
            r.idle()
                && matches!(&r.task.status, Status::Failed(f) if f.kind.retry_helps())
                && super::multi::row_plan(r)
                    .actions
                    .contains(&solen_app::Action::Resume)
        })
        .map(|r| r.task.id)
        .collect()
}

fn filtered_preview_indices(batch: &Batch, st: &BatchStageState, cx: &gpui_kit::App) -> Vec<usize> {
    let q = st.search_input.read(cx).value().trim().to_lowercase();
    let min_bytes = st.min_size.min_bytes();
    let mut indices: Vec<usize> = batch
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            let tab_ok = match st.preview_tab {
                PreviewTab::All => true,
                PreviewTab::Ready => matches!(item.probe_state, BatchProbeState::Ready),
                PreviewTab::Probing => matches!(item.probe_state, BatchProbeState::Probing),
                PreviewTab::NeedsAttention => {
                    matches!(item.probe_state, BatchProbeState::NeedsAttention { .. })
                }
                PreviewTab::Merged => item.merged_lines.len() > 1,
                PreviewTab::Existing => {
                    matches!(item.duplicate, BatchDuplicate::ExistingTask { .. })
                }
                PreviewTab::Suspected => {
                    matches!(item.duplicate, BatchDuplicate::Suspected { .. })
                }
                PreviewTab::Unusable => {
                    matches!(item.probe_state, BatchProbeState::Unusable { .. })
                }
            };
            if !tab_ok {
                return false;
            }
            if let Some(k) = st.kind_filter
                && item.media_kind != k
            {
                return false;
            }
            if let Some(ext) = &st.ext_filter
                && item_extension(item).as_deref() != Some(ext.as_str())
            {
                return false;
            }
            if min_bytes > 0 && item.meta.size.unwrap_or(0) < min_bytes {
                return false;
            }
            if !q.is_empty() {
                let hit = item.display_title().to_lowercase().contains(&q)
                    || item.raw_text.to_lowercase().contains(&q);
                if !hit {
                    return false;
                }
            }
            true
        })
        .map(|(idx, _)| idx)
        .collect();

    indices.sort_by(|&a, &b| {
        let ia = &batch.items[a];
        let ib = &batch.items[b];
        let ord = match st.sort_by {
            PreviewSort::Ordinal => ia.ordinal.cmp(&ib.ordinal),
            PreviewSort::Name => ia
                .display_title()
                .to_lowercase()
                .cmp(&ib.display_title().to_lowercase()),
            PreviewSort::Kind => media_kind_label(ia.media_kind)
                .cmp(media_kind_label(ib.media_kind))
                .then_with(|| ia.ordinal.cmp(&ib.ordinal)),
            PreviewSort::Size => ia
                .meta
                .size
                .unwrap_or(0)
                .cmp(&ib.meta.size.unwrap_or(0))
                .then_with(|| ia.ordinal.cmp(&ib.ordinal)),
            PreviewSort::State => preview_state_sort_rank(ia)
                .cmp(&preview_state_sort_rank(ib))
                .then_with(|| ia.ordinal.cmp(&ib.ordinal)),
        };
        if st.sort_desc { ord.reverse() } else { ord }
    });
    indices
}

fn preview_state_sort_rank(item: &BatchItem) -> u8 {
    match (&item.probe_state, &item.duplicate) {
        (BatchProbeState::NeedsAttention { .. }, _) => 0,
        (_, BatchDuplicate::Suspected { .. }) => 1,
        (BatchProbeState::Ready, BatchDuplicate::None) => 2,
        (BatchProbeState::Probing, _) => 3,
        (_, BatchDuplicate::ExistingTask { .. }) => 4,
        (BatchProbeState::Unusable { .. }, _) => 5,
    }
}

fn build_preview_row_data(batch: &Batch, item: &BatchItem, tasks: &Tasks) -> PreviewRowData {
    let host = item
        .url
        .as_ref()
        .map(format::source)
        .unwrap_or_else(|| tr!("无效输入", "無效輸入", "Invalid input").to_owned());
    let mut sub_parts = vec![host];
    if item.merged_lines.len() > 1 {
        let n = item.merged_lines.len();
        let why = match item.merged_basis.unwrap_or(MergedBasis::Request) {
            MergedBasis::InfoHash => tr_format!(
                "同一信息哈希出现 {n} 次",
                "同一資訊雜湊出現 {n} 次",
                "Same info-hash ×{n}"
            ),
            MergedBasis::MediaId => tr_format!(
                "同一媒体出现 {n} 次",
                "同一媒體出現 {n} 次",
                "Same media ×{n}"
            ),
            MergedBasis::StrongEtag => tr_format!(
                "同源同一 ETag 出现 {n} 次",
                "同源同一 ETag 出現 {n} 次",
                "Same ETag ×{n}"
            ),
            MergedBasis::Request => tr_format!(
                "相同请求出现 {n} 次",
                "相同請求出現 {n} 次",
                "Same request ×{n}"
            ),
        };
        sub_parts.push(why);
    } else if let BatchDuplicate::Suspected { basis } = &item.duplicate {
        sub_parts.push(match basis {
            SuspectedBasis::SameNameAndSizeInBatch { ordinal } => tr_format!(
                "与第 {ordinal} 条同名同大小",
                "與第 {ordinal} 條同名同大小",
                "Same name & size as #{ordinal}"
            ),
            SuspectedBasis::SameNameAndSizeInList { .. } => tr!(
                "与列表已有任务同名同大小",
                "與清單已有任務同名同大小",
                "Same name & size in list"
            )
            .to_owned(),
        });
    }

    let kind_text = media_kind_label(item.media_kind).to_owned();
    let size_text = match item.meta.size {
        Some(bytes) if item.meta.exact_size => format::bytes(bytes),
        Some(bytes) => tr_format!("约 {}", "約 {}", "≈ {}", format::bytes(bytes)),
        None => "—".to_owned(),
    };
    let narrow_sub = if item.can_correct_link(&batch.source) {
        sub_parts.join(" · ")
    } else {
        format!("{kind_text} · {size_text}")
    };

    let mut existing_task = None;
    let (status_text, status_tone) = match (&item.probe_state, &item.duplicate) {
        (BatchProbeState::Unusable { reason }, _) => {
            let why = match reason {
                BatchUnusable::Drm => tr!(
                    "无法下载 · 有 DRM",
                    "無法下載 · 有 DRM",
                    "Unavailable · DRM"
                )
                .to_owned(),
                BatchUnusable::DeadLink {
                    status: Some(code), ..
                } => tr_format!(
                    "无法下载 · 链接失效（{code}）",
                    "無法下載 · 連結失效（{code}）",
                    "Unavailable · HTTP {code}"
                ),
                BatchUnusable::DeadLink { status: None, .. } => tr!(
                    "无法下载 · 内容不可用",
                    "無法下載 · 內容不可用",
                    "Unavailable"
                )
                .to_owned(),
                BatchUnusable::InvalidLink { .. } => {
                    tr!("无法下载 · 链接无效", "無法下載 · 連結無效", "Invalid link").to_owned()
                }
                BatchUnusable::Unsupported { .. } => tr!(
                    "无法下载 · 格式不支持",
                    "無法下載 · 格式不支援",
                    "Unsupported"
                )
                .to_owned(),
            };
            (why, Tone::Muted)
        }
        (
            _,
            BatchDuplicate::ExistingTask {
                task_id,
                torrent_locked,
            },
        ) => {
            existing_task = Some(*task_id);
            let state_hint = tasks
                .row(*task_id)
                .map(|r| match &r.task.status {
                    Status::Done => r.task.finished_at.and_then(clock::day).map_or_else(
                        || tr!("已完成", "已完成", "Completed").to_owned(),
                        |d| tr_format!("已完成 {d}", "已完成 {d}", "Done {d}"),
                    ),
                    Status::Running | Status::Preparing => {
                        tr!("进行中", "進行中", "Active").to_owned()
                    }
                    Status::Queued => tr!("排队中", "排隊中", "Queued").to_owned(),
                    Status::Paused => tr!("已暂停", "已暫停", "Paused").to_owned(),
                    Status::Waiting(_) | Status::Failed(_) | Status::DiscardUnfinished => {
                        tr!("等你处理", "等你處理", "Waiting").to_owned()
                    }
                })
                .unwrap_or_else(|| tr!("已在列表", "已在清單", "In list").to_owned());
            let txt = if *torrent_locked {
                tr_format!(
                    "已在列表 · {state_hint}（种子占用）",
                    "已在清單 · {state_hint}（種子佔用）",
                    "In list · {state_hint} (locked)"
                )
            } else {
                tr_format!(
                    "已在列表 · {state_hint}",
                    "已在清單 · {state_hint}",
                    "In list · {state_hint}"
                )
            };
            (txt, Tone::Normal)
        }
        (BatchProbeState::NeedsAttention { attention }, _) => {
            let txt = match attention {
                BatchAttention::LoginRequired {
                    plugin_name: Some(name),
                    ..
                } => {
                    tr_format!("需要登录 · {name}", "需要登入 · {name}", "Sign-in · {name}")
                }
                BatchAttention::LoginRequired {
                    plugin_name: None, ..
                } => tr!("需要登录", "需要登入", "Sign-in required").to_owned(),
                BatchAttention::PluginMissing { plugin_name, .. } => {
                    tr_format!(
                        "缺少插件 · {plugin_name}",
                        "缺少外掛 · {plugin_name}",
                        "Plugin · {plugin_name}"
                    )
                }
                BatchAttention::AuthOrChallenge {
                    status: Some(code), ..
                } => {
                    tr_format!(
                        "需要验证或登录（{code}）",
                        "需要驗證或登入（{code}）",
                        "Auth required ({code})"
                    )
                }
                BatchAttention::AuthOrChallenge { status: None, .. } => {
                    tr!("需要验证或登录", "需要驗證或登入", "Auth required").to_owned()
                }
                BatchAttention::Transient { .. } => tr!(
                    "探测受阻 · 开始时重试",
                    "探測受阻 · 開始時重試",
                    "Probe failed · Retry on start"
                )
                .to_owned(),
            };
            (txt, Tone::Warn)
        }
        (_, BatchDuplicate::Suspected { .. }) => (
            tr!("疑似重复", "疑似重複", "Suspected duplicate").to_owned(),
            Tone::Warn,
        ),
        (BatchProbeState::Probing, _) if !item.overrides.is_empty() => {
            (override_summary(&item.overrides, batch), Tone::Accent)
        }
        (BatchProbeState::Probing, _) => {
            let txt = if let Some(secs) = item.meta.duration_secs.filter(|&s| s > 0) {
                let clock_str = format::clock(Duration::from_secs(secs));
                tr_format!(
                    "探测中 · {clock_str}",
                    "探測中 · {clock_str}",
                    "Probing · {clock_str}"
                )
            } else {
                tr!("探测中", "探測中", "Probing").to_owned()
            };
            (txt, Tone::Normal)
        }
        (BatchProbeState::Ready, _) if !item.overrides.is_empty() => {
            (override_summary(&item.overrides, batch), Tone::Accent)
        }
        (BatchProbeState::Ready, _) if item.merged_lines.len() > 1 => {
            let mut parts = vec![tr_format!(
                "×{} 已合并",
                "×{} 已合併",
                "×{} merged",
                item.merged_lines.len()
            )];
            if let Some((_, h)) = item.meta.resolution {
                parts.push(format!("{h}p"));
            }
            if let Some(secs) = item.meta.duration_secs.filter(|&s| s > 0) {
                parts.push(format::clock(Duration::from_secs(secs)));
            }
            (parts.join(" · "), Tone::Normal)
        }
        (BatchProbeState::Ready, _) => {
            let mut details = Vec::new();
            if item.meta.live {
                details.push(tr!("直播", "直播", "Live").to_owned());
            } else if item.overrides.effective_audio_only(&batch.preferences)
                && item.media_kind.uses_video_preferences()
            {
                details.push(tr!("只要音频", "只要音訊", "Audio only").to_owned());
            } else if let Some((_, h)) = item.meta.resolution {
                details.push(format!("{h}p"));
            }
            if let Some(secs) = item.meta.duration_secs.filter(|&s| s > 0) {
                details.push(format::clock(Duration::from_secs(secs)));
            }
            if details.is_empty() {
                details.push(tr!("可下载", "可下載", "Ready").to_owned());
            }
            (details.join(" · "), Tone::Normal)
        }
    };

    PreviewRowData {
        item_id: item.id,
        title: item.display_title(),
        sub: sub_parts.join(" · "),
        narrow_sub,
        kind_text,
        size_text,
        status_text,
        status_tone,
        checked: item.checked,
        can_check: item.can_check(),
        can_override: item.probe_state.checkable(),
        can_correct: item.can_correct_link(&batch.source),
        has_overrides: !item.overrides.is_empty(),
        existing_task,
    }
}

fn override_summary(ov: &BatchItemOverride, batch: &Batch) -> String {
    let mut parts = vec![tr!("单独设置", "單獨設定", "Custom").to_owned()];
    if let Some(audio) = ov.audio_only {
        if audio {
            parts.push(tr!("只要音频", "只要音訊", "Audio only").to_owned());
        } else if batch.preferences.audio_only {
            parts.push(tr!("保留画面", "保留畫面", "Include video").to_owned());
        }
    }
    if let Some(cap) = ov.max_height {
        match cap {
            Some(h) => parts.push(format!("{}p", h.get())),
            None => parts.push(tr!("不限画质", "不限畫質", "No cap").to_owned()),
        }
    }
    if ov.custom_name.is_some() {
        parts.push(tr!("自定义名称", "自訂名稱", "Renamed").to_owned());
    }
    parts.join(" · ")
}

fn build_active_row_data(
    row: &Row,
    tasks: &Tasks,
    now: Instant,
    in_failed_group: bool,
) -> ActiveRowData {
    let source = format::source(&row.task.spec.url);
    let kind_str = match &row.task.spec.kind {
        Kind::Pending(_) => tr!("待确定", "待確定", "Pending"),
        Kind::Hls(h) if h.audio_only => tr!("只要音频", "只要音訊", "Audio only"),
        Kind::Hls(_) => format::stream_kind(&row.task.spec.url).label(),
        Kind::FlvLive(_) => "HTTP-FLV",
        Kind::File(_) => tr!("文件", "檔案", "File"),
        Kind::Torrent(_) => "BT",
        Kind::Cloud(_) => tr!("云离线", "雲離線", "Cloud"),
        Kind::Web(w) if w.video.is_none() => tr!("只要音频", "只要音訊", "Audio only"),
        Kind::Web(_) => tr!("网页视频", "網頁影片", "Web video"),
    };
    let sub = format!("{source} · {kind_str}");

    let size_text = if row.task.status == Status::Done
        && let Some(res) = &row.task.result
    {
        format::bytes(res.bytes)
    } else if let Some(a) = FileAmount::of(row) {
        if let Some(tot) = a.total {
            format::bytes(tot)
        } else if a.bytes > 0 {
            format::bytes(a.bytes)
        } else {
            "—".to_owned()
        }
    } else if let Some(res) = &row.task.result {
        format::bytes(res.bytes)
    } else if let Some(a) = Amount::of(row).filter(|a| a.bytes > 0) {
        format::bytes(a.bytes)
    } else {
        "—".to_owned()
    };

    let (status_text, right_text, inline_action, ring, warn) = match &row.task.status {
        Status::Preparing => (
            tr!("准备中", "準備中", "Preparing").to_owned(),
            String::new(),
            None,
            MiniRing::Preparing,
            false,
        ),
        Status::Waiting(ask) => {
            let (reason, btn_lbl) = match ask {
                Ask::Quality => (
                    tr!("等待选择画质", "等待選擇畫質", "Choose quality").to_owned(),
                    tr!("选画质", "選畫質", "Quality"),
                ),
                Ask::Files => (
                    tr!("等待选择文件", "等待選擇檔案", "Choose files").to_owned(),
                    tr!("选文件", "選檔案", "Files"),
                ),
                Ask::Stream => (
                    tr!("等待选择视频流", "等待選擇影音串流", "Choose stream").to_owned(),
                    tr!("选视频流", "選影音串流", "Streams"),
                ),
                Ask::Confirm => (
                    tr!("开始前确认", "開始前確認", "Confirm").to_owned(),
                    tr!("确认", "確認", "Confirm"),
                ),
                Ask::Page(PageAsk::Login) => (
                    tr!("网站要求登录", "網站要求登入", "Sign-in required").to_owned(),
                    tr!("去登录", "去登入", "Sign in"),
                ),
                Ask::Page(PageAsk::Challenge) => (
                    tr!(
                        "网站要求人机验证",
                        "網站要求人機驗證",
                        "Verification required"
                    )
                    .to_owned(),
                    tr!("去验证", "去驗證", "Verify"),
                ),
                Ask::Page(PageAsk::Play) => (
                    if matches!(row.preparation, Some(Stage::Asking(_))) {
                        tr!("需要点击播放", "需要按一下播放", "Play video").to_owned()
                    } else {
                        tr!("等待打开网页", "等待開啟網頁", "Open page").to_owned()
                    },
                    tr!("播放", "播放", "Play"),
                ),
                Ask::Components => (
                    tr!("需要安装插件", "需要安裝外掛", "Plugin required").to_owned(),
                    tr!("安装插件", "安裝外掛", "Install"),
                ),
                Ask::Duplicate => (
                    tr!("已有同名文件", "已有同名檔案", "File exists").to_owned(),
                    tr!("处理重名", "處理重名", "Resolve"),
                ),
                Ask::AccountRequired => (
                    tr!("需要插件账号", "需要外掛帳號", "Plugin account required").to_owned(),
                    tr!("去登录", "去登入", "Sign in"),
                ),
            };
            (
                reason,
                String::new(),
                Some(InlineAct::Drill(btn_lbl)),
                MiniRing::Needs,
                true,
            )
        }
        Status::Running => {
            let share = row.progress_share();
            let pct = share.map(|p| format!("{}%", (p * 100.0).round() as u32));
            let st_txt = match pct {
                Some(p) => tr_format!("下载中 · {p}", "下載中 · {p}", "Downloading · {p}"),
                None => tr!("下载中", "下載中", "Downloading").to_owned(),
            };
            let rate = row.rate.bytes_per_second(now);
            let sp = if rate > 0.0 {
                format!("{}/s", format::bytes(rate as u64))
            } else {
                String::new()
            };
            let ring_col = if row.recording() {
                theme::live()
            } else {
                theme::accent()
            };
            (
                st_txt,
                sp,
                None,
                MiniRing::Progress(share.unwrap_or(0.08).max(0.05), ring_col),
                false,
            )
        }
        Status::Queued => {
            let rank = tasks.queue_rank(row.task.id).unwrap_or(1);
            (
                tr_format!(
                    "排队 · 第 {rank} 位",
                    "排隊 · 第 {rank} 位",
                    "Queued · #{rank}"
                ),
                String::new(),
                None,
                MiniRing::Queued,
                false,
            )
        }
        Status::Paused => (
            tr!("已暂停", "已暫停", "Paused").to_owned(),
            String::new(),
            None,
            MiniRing::Progress(
                row.progress_share().unwrap_or(0.0),
                theme::alpha(theme::ink(), 0.5),
            ),
            false,
        ),
        Status::Failed(failure) => {
            let f_txt = format::failure(failure.kind);
            let kept = FileAmount::of(row)
                .filter(|a| a.bytes > 0)
                .map(|a| format::bytes(a.bytes));
            let detail = match kept {
                Some(b) => tr_format!(
                    "{} · 已下 {b} 保留",
                    "{} · 已下 {b} 保留",
                    "{} · {b} kept",
                    f_txt.short
                ),
                None => f_txt.reason.to_owned(),
            };
            let act = if in_failed_group {
                None
            } else if failure.kind.retry_helps() {
                Some(InlineAct::Retry)
            } else {
                Some(InlineAct::Drill(tr!("查看", "查看", "View")))
            };
            (detail, String::new(), act, MiniRing::Needs, true)
        }
        Status::DiscardUnfinished => (
            tr!("放弃未完成", "放棄未完成", "Discard incomplete").to_owned(),
            String::new(),
            Some(InlineAct::Drill(tr!("处理", "處理", "Resolve"))),
            MiniRing::Needs,
            true,
        ),
        Status::Done => {
            let detail = row.task.result.as_ref().map_or_else(
                || tr!("已完成", "已完成", "Completed").to_owned(),
                |res| {
                    tr_format!(
                        "完成 · {}",
                        "完成 · {}",
                        "Done · {}",
                        finished_text(&row.task.spec, res)
                    )
                },
            );
            let when = row
                .task
                .finished_at
                .and_then(clock::day)
                .unwrap_or_default();
            (detail, when, None, MiniRing::Done, false)
        }
    };

    ActiveRowData {
        task_id: row.task.id,
        title: row.task.spec.title.clone(),
        sub,
        status_text,
        size_text,
        right_text,
        inline_action,
        ring,
        warn,
        in_failed_group,
    }
}

fn render_mini_ring(ring: MiniRing) -> AnyElement {
    let frame = div().size(px(18.)).flex_none();
    let track = theme::alpha(theme::ink(), 0.14);
    match ring {
        MiniRing::Needs => frame
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .border(px(1.5))
            .border_dashed()
            .border_color(theme::alpha(theme::warn(), 0.9))
            .child(widgets::dot(theme::warn(), 5.))
            .into_any_element(),
        MiniRing::Queued => frame
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .border(px(1.5))
            .border_dashed()
            .border_color(theme::outline())
            .child(
                div()
                    .size(px(8.))
                    .rounded_full()
                    .border(px(1.5))
                    .border_color(theme::alpha(theme::ink(), 0.2)),
            )
            .into_any_element(),
        MiniRing::Preparing | MiniRing::Progress(..) | MiniRing::Done => {
            let (from, span, color) = match ring {
                MiniRing::Preparing => (0.0, 0.28, theme::accent()),
                MiniRing::Progress(frac, col) => (0.0, frac, col),
                MiniRing::Done => (0.0, 1.0, theme::alpha(theme::ink(), 0.34)),
                MiniRing::Needs | MiniRing::Queued => unreachable!(),
            };
            frame
                .child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, (), window, _| {
                            widgets::ring::arc(bounds, 2.0, 0.0, 1.0, track, window);
                            widgets::ring::arc(bounds, 2.0, from, span, color, window);
                        },
                    )
                    .size_full(),
                )
                .into_any_element()
        }
    }
}

fn media_kind_label(kind: BatchMediaKind) -> &'static str {
    match kind {
        BatchMediaKind::Unknown => tr!("待确定", "待確定", "Pending"),
        BatchMediaKind::File => tr!("文件", "檔案", "File"),
        BatchMediaKind::Hls => "HLS",
        BatchMediaKind::Dash => "DASH",
        BatchMediaKind::WebVideo => tr!("网页视频", "網頁影片", "Web video"),
        BatchMediaKind::WebPage => tr!("网页", "網頁", "Web page"),
        BatchMediaKind::Torrent => "BT",
        BatchMediaKind::Cloud => tr!("云离线", "雲離線", "Cloud"),
    }
}

fn item_extension(item: &BatchItem) -> Option<String> {
    if let Some(ext) = &item.meta.extension
        && !ext.is_empty()
    {
        return Some(ext.to_ascii_lowercase());
    }
    let title = item.display_title();
    let (_, ext) = title.rsplit_once('.')?;
    (!ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| ext.to_ascii_lowercase())
}

fn render_tab_pill(
    id: impl Into<gpui_kit::ElementId>,
    label: &'static str,
    count: usize,
    active: bool,
    warn: bool,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> impl IntoElement {
    let text_col = if warn {
        theme::warn()
    } else if active {
        theme::ink()
    } else {
        theme::ink_2()
    };
    let count_col = if warn {
        theme::warn()
    } else if active {
        theme::accent()
    } else {
        theme::ink_3()
    };
    let pill = div()
        .id(id.into())
        .h(px(30.))
        .px(px(11.))
        .flex_none()
        .flex()
        .items_center()
        .gap(px(6.))
        .rounded(px(8.))
        .text_size(px(12.5))
        .text_color(text_col)
        .cursor_pointer()
        .on_click(on_click)
        .child(label)
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(count_col)
                .child(count.to_string()),
        );
    if active {
        widgets::lit(
            pill,
            Toward::Left,
            if warn { theme::warn() } else { theme::accent() },
        )
    } else {
        pill.border_1()
            .border_color(gpui_kit::transparent_black())
            .hover(|s| s.bg(theme::wash()))
    }
}

fn small_filter_pill(
    id: &'static str,
    label: impl Into<SharedString>,
    active: bool,
) -> gpui_kit::Stateful<Div> {
    div()
        .id(id)
        .h(px(30.))
        .px(px(10.))
        .flex_none()
        .flex()
        .items_center()
        .rounded(px(8.))
        .border_1()
        .border_color(if active {
            theme::outline()
        } else {
            theme::rule()
        })
        .bg(if active {
            theme::hover()
        } else {
            theme::wash()
        })
        .text_size(px(12.))
        .text_color(if active {
            theme::accent()
        } else {
            theme::ink_2()
        })
        .cursor_pointer()
        .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
        .child(label.into())
}

fn dropdown_option(
    id: impl Into<gpui_kit::ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id.into())
        .h(px(30.))
        .px(px(10.))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .rounded(px(8.))
        .text_size(px(12.5))
        .text_color(if selected {
            theme::accent()
        } else {
            theme::ink()
        })
        .cursor_pointer()
        .hover(|s| s.bg(theme::wash()))
        .on_click(on_click)
        .child(label.into())
        .when(selected, |el| el.child("✓"))
}

fn tri_checkbox(state: TriCheck) -> Div {
    let frame = div()
        .size(px(16.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(5.))
        .border_1()
        .text_size(px(11.));
    match state {
        TriCheck::All => frame
            .bg(theme::accent())
            .border_color(theme::accent())
            .text_color(theme::on())
            .child("✓"),
        TriCheck::Mid => frame
            .border_color(theme::accent())
            .text_color(theme::accent())
            .child("−"),
        TriCheck::Off => frame.border_color(theme::outline()),
    }
}

fn row_checkbox(checked: bool, enabled: bool) -> Div {
    let frame = div()
        .size(px(16.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(5.))
        .border_1()
        .text_size(px(11.));
    if !enabled {
        frame.border_color(theme::alpha(theme::ink(), 0.16))
    } else if checked {
        frame
            .bg(theme::accent())
            .border_color(theme::accent())
            .text_color(theme::on())
            .child("✓")
    } else {
        frame.border_color(theme::outline())
    }
}

fn split_bytes_pair(bytes: u64) -> (String, String) {
    let text = format::bytes(bytes);
    match text.split_once(' ') {
        Some((n, u)) => (n.to_owned(), u.to_owned()),
        None => (text, String::new()),
    }
}
