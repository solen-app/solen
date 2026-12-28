//! 左栏的任务列表：分四组（等你处理、进行中、已暂停、已完成；空的组不显示），组标题也是一行。虚拟列表，只排、只画
//! 看得见的行；它是单独缓存的视图，窗口为背景逐帧重画时不跟着重画，只在任务或选中变了、有准备中的行要转动时重画。

use std::time::{Duration, Instant};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Bounds, ClickEvent, Context, Entity, EventEmitter, FontWeight,
    Hsla, InteractiveElement as _, IntoElement, ListAlignment, ListState, ParentElement as _,
    Render, StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, canvas, div,
    linear_color_stop, linear_gradient, list, point, px, relative, size,
};
use solen_app::{
    Ask, Batch, BatchId, BatchMediaKind, BatchPhase, BatchProbeState, CloudProgress, Kind,
    LiveReservation, LiveReservationId, LiveReservationStatus, Offer, PageAsk, Stage, Status, Step,
    TaskId, TorrentPhase,
};

use crate::tasks::{Amount, FileAmount, Row, Tasks, finished_text};
use crate::widgets::{self, Button, Kind as ButtonKind, Size, Toward};
use crate::{clock, format, theme};
use gpui_kit::component::scroll::ScrollableElement as _;

/// 一行的高。
const ROW_HEIGHT: f32 = 58.;
/// 相邻两行的间距。
const ROW_GAP: f32 = 5.;
/// 行首小环的边长与环宽。
const MARK: f32 = 30.;
const MARK_WIDTH: f32 = 3.;
/// 准备中的小弧：占整圈多少、转一圈多久、多久重画一次。
const SEEK_SPAN: f32 = 0.28;
const SEEK_TURN: Duration = Duration::from_millis(1600);
const SEEK_FRAME: Duration = Duration::from_millis(50);

/// 列表里的一组。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Group {
    /// 停下等用户、失败、放弃没做完：进这个状态的先后，新的在上
    Waiting,
    /// 等待开播的直播预约：新建预约先后，新的在上
    LiveSentinel,
    /// 准备中、在运行、放弃中：新建先后，旧的在上
    Active,
    /// 等待下载名额：启动顺序（queue_pos ASC, id ASC）
    Queued,
    /// 暂停：新建先后
    Paused,
    /// 完成：在做种的在最前，其余按完成时刻、新的在上，没有完成时刻的（旧版本完成的）在后、按新建先后
    Done,
}

impl Group {
    fn of(row: &Row) -> Group {
        if row.discarding {
            return Group::Active;
        }
        match &row.task.status {
            Status::Waiting(_) | Status::Failed(_) | Status::DiscardUnfinished => Group::Waiting,
            Status::Preparing | Status::Running => Group::Active,
            Status::Queued => Group::Queued,
            Status::Paused => Group::Paused,
            Status::Done => Group::Done,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Group::Waiting => tr!("等你处理", "等你處理", "Needs attention"),
            Group::LiveSentinel => tr!("等待开播", "等待開播", "Awaiting live"),
            Group::Active => tr!("进行中", "進行中", "Active"),
            Group::Queued => tr!("排队中", "排隊中", "Queued"),
            Group::Paused => tr!("已暂停", "已暫停", "Paused"),
            Group::Done => tr!("已完成", "已完成", "Completed"),
        }
    }
}

/// 列表的类型筛选。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum KindFilter {
    #[default]
    All,
    File,
    Video,
    Live,
    Torrent,
    Cloud,
}

impl KindFilter {
    pub const ALL: [KindFilter; 6] = [
        KindFilter::All,
        KindFilter::File,
        KindFilter::Video,
        KindFilter::Live,
        KindFilter::Torrent,
        KindFilter::Cloud,
    ];

    pub fn label(self) -> &'static str {
        match self {
            KindFilter::All => tr!("全部类型", "全部類型", "All types"),
            KindFilter::File => tr!("文件", "檔案", "Files"),
            KindFilter::Video => tr!("视频", "影片", "Video"),
            KindFilter::Live => tr!("直播", "直播", "Live"),
            KindFilter::Torrent => "BT",
            KindFilter::Cloud => tr!("云离线", "雲離線", "Cloud"),
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            KindFilter::All => tr!("全部", "全部", "All"),
            _ => self.label(),
        }
    }

    fn matches(self, row: &Row) -> bool {
        match self {
            KindFilter::All => true,
            KindFilter::File => matches!(row.task.spec.kind, Kind::File(_)),
            KindFilter::Video => {
                (matches!(row.task.spec.kind, Kind::Hls(_)) && !row.recording())
                    || matches!(row.task.spec.kind, Kind::Web(_))
            }
            KindFilter::Live => row.recording(),
            KindFilter::Torrent => matches!(row.task.spec.kind, Kind::Torrent(_)),
            KindFilter::Cloud => matches!(row.task.spec.kind, Kind::Cloud(_)),
        }
    }

    fn matches_batch(self, batch: &Batch, members: &[&Row]) -> bool {
        if self == KindFilter::All {
            return true;
        }
        if batch.phase == BatchPhase::Previewing {
            batch.items.iter().any(|item| match self {
                KindFilter::All => true,
                KindFilter::File => item.media_kind == BatchMediaKind::File,
                KindFilter::Video => item.media_kind.uses_video_preferences() && !item.meta.live,
                KindFilter::Live => item.meta.live,
                KindFilter::Torrent => item.media_kind == BatchMediaKind::Torrent,
                KindFilter::Cloud => false,
            })
        } else {
            members.iter().any(|row| self.matches(row))
        }
    }
}

/// 排队行拖动时的负载。
#[derive(Clone, Copy)]
struct DraggedQueued(TaskId);

struct DragGhost {
    title: String,
}

impl Render for DragGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(12.))
            .py(px(6.))
            .rounded(px(widgets::CONTROL_RADIUS))
            .bg(theme::bg())
            .border_1()
            .border_color(theme::accent())
            .text_size(px(13.))
            .text_color(theme::ink())
            .child(self.title.clone())
    }
}

/// 列表当前选中的对象（单任务、整个批次或等待开播的直播预约）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum SelectedItem {
    Task(TaskId),
    Batch(BatchId),
    LiveReservation(LiveReservationId),
}

/// 列表的一行：组标题（组与里面的条目数）、一个批次、一条直播预约、一个任务（`from_batch` 表示由后台运行中的批次浮出到「等你处理」或搜索结果的单条），或排队组末尾的拖放区。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Entry {
    Group(Group, usize),
    Batch(BatchId, Group),
    LiveReservation(LiveReservationId),
    Task {
        id: TaskId,
        group: Group,
        from_batch: Option<BatchId>,
    },
    QueueTail,
}

impl Entry {
    fn selectable(self) -> Option<SelectedItem> {
        match self {
            Entry::Batch(id, _) => Some(SelectedItem::Batch(id)),
            Entry::LiveReservation(id) => Some(SelectedItem::LiveReservation(id)),
            Entry::Task { id, .. } => Some(SelectedItem::Task(id)),
            Entry::Group(..) | Entry::QueueTail => None,
        }
    }
}

/// 选中怎么换的。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum By {
    /// 用户要看这个任务：点了这一行，或在托盘菜单里点了它
    Click,
    /// 粘贴建出来的，或粘贴的种子已在任务里
    Paste,
    /// 监听自动添加，保留筛选外的任务详情，不抢占文件名输入焦点
    Clipboard,
    /// 上下键
    Key,
    /// 选中的任务没了、换到旁边的；原来没有任务、有了第一个
    List,
}

/// 列表告诉窗口的。
pub enum ListEvent {
    /// 选中换了；`from_batch` 非空表示点的是从批次浮出的单条任务（单任务舞台左上显示 `‹ 批次名` 返回）
    Selected {
        item: Option<SelectedItem>,
        from_batch: Option<BatchId>,
        by: By,
    },
    /// 多选集合发生变化
    SelectionChanged,
    /// 点击「排队中」组标题右侧的「同时 N 个 ▾」
    OpenConcurrency,
    /// 点击空筛选结果中的「清除筛选」
    ClearFilters,
}

pub struct TaskList {
    tasks: Entity<Tasks>,
    anchors: widgets::AnchorStore,
    /// 按显示的顺序
    entries: Vec<Entry>,
    state: ListState,
    selected: Option<SelectedItem>,
    /// 多选集合（数量 >= 2 时进入多选模式；按选中或列表顺序维护）
    multi: Vec<TaskId>,
    /// Shift 连选锚点
    anchor: Option<TaskId>,
    /// 搜索过滤关键词（小写匹配任务名、来源主机、文件名）
    search: String,
    /// 类型筛选
    kind_filter: KindFilter,
    compact: bool,
    /// 用户主动取消选中并停留在新建首页，后台任务变化时不自动抢回第一项。
    unselected: bool,
    /// 要选中、还没加进列表的对象（粘贴的结果可能比事件先到）：加进来时选中它
    wanted: Option<(SelectedItem, By)>,
    /// 有准备中的行时让小弧转动的定时器；没有时为 None
    spinning: Option<Task<()>>,
    /// 小弧从哪一刻开始转
    spin_since: Instant,
    /// 主窗口隐藏到托盘期间暂停列表转圈定时器，避免后台 20 Hz 无效刷新
    suspended: bool,
    _tasks: Subscription,
}

impl EventEmitter<ListEvent> for TaskList {}

impl TaskList {
    pub fn new(
        tasks: Entity<Tasks>,
        anchors: widgets::AnchorStore,
        cx: &mut Context<Self>,
    ) -> TaskList {
        cx.observe_global::<crate::i18n::LocaleChanged>(|_, cx| cx.notify())
            .detach();
        let observing = cx.observe(&tasks, |this: &mut Self, _, cx| this.sync(cx));
        let mut list = TaskList {
            tasks,
            anchors,
            entries: Vec::new(),
            state: ListState::new(0, ListAlignment::Top, px(ROW_HEIGHT * 4.)),
            selected: None,
            multi: Vec::new(),
            anchor: None,
            search: String::new(),
            kind_filter: KindFilter::All,
            compact: false,
            unselected: false,
            wanted: None,
            spinning: None,
            spin_since: Instant::now(),
            suspended: false,
            _tasks: observing,
        };
        list.sync(cx);
        list.selected = list.first_selectable();
        list.anchor = list.selected();
        list
    }

    pub fn selected(&self) -> Option<TaskId> {
        match self.selected {
            Some(SelectedItem::Task(id)) => Some(id),
            _ => None,
        }
    }

    pub fn selected_batch(&self) -> Option<BatchId> {
        match self.selected {
            Some(SelectedItem::Batch(id)) => Some(id),
            _ => None,
        }
    }

    pub fn selected_live_reservation(&self) -> Option<LiveReservationId> {
        match self.selected {
            Some(SelectedItem::LiveReservation(id)) => Some(id),
            _ => None,
        }
    }

    pub fn selected_item(&self) -> Option<SelectedItem> {
        self.selected
    }

    /// 当前是否正选中单任务 `id`，或已有待同步选中该单任务的请求。
    pub fn is_selected_or_wanted_task(&self, id: TaskId) -> bool {
        let target = SelectedItem::Task(id);
        self.selected == Some(target)
            || matches!(self.wanted, Some((wanted, _)) if wanted == target)
    }

    /// 当前是否已有选中项或待同步的选中目标。
    pub fn has_selection_or_wanted(&self) -> bool {
        self.selected.is_some() || self.wanted.is_some()
    }

    /// 批次 `id` 在当前搜索词与类型筛选下是否可见（不修改现有筛选条件）。
    pub fn batch_matches_filters(&self, id: BatchId, cx: &gpui_kit::App) -> bool {
        let q = self.search.trim().to_lowercase();
        if self.kind_filter == KindFilter::All && q.is_empty() {
            return true;
        }
        let tasks = self.tasks.read(cx);
        arrange_all(
            tasks.rows(),
            tasks.batches(),
            tasks.live_reservations(),
            self.kind_filter,
            &q,
        )
        .iter()
        .any(|entry| matches!(entry, Entry::Batch(bid, _) if *bid == id))
    }

    /// 当前是否处于多选模式（选中了 2 个及以上任务）。
    pub fn is_multi(&self) -> bool {
        self.multi.len() >= 2
    }

    /// 当前多选的任务编号列表（按列表当前顺序排好）。
    pub fn multi_selected(&self) -> Vec<TaskId> {
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Task { id, .. } if self.multi.contains(id) => Some(*id),
                _ => None,
            })
            .collect()
    }

    /// 清除多选，回到单选。
    pub fn clear_multi(&mut self, cx: &mut Context<Self>) {
        if self.multi.is_empty() {
            return;
        }
        self.multi.clear();
        cx.emit(ListEvent::SelectionChanged);
        cx.notify();
    }

    /// 选中当前列表里列出的全部任务（⌘A / Ctrl+A）。
    pub fn select_all_visible(&mut self, cx: &mut Context<Self>) {
        let all: Vec<TaskId> = self
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Task { id, .. } => Some(*id),
                Entry::Group(..)
                | Entry::Batch(..)
                | Entry::LiveReservation(..)
                | Entry::QueueTail => None,
            })
            .collect();
        if all.len() >= 2 {
            self.unselected = false;
            self.multi = all;
            if self.selected.is_none() {
                self.selected = self.multi.first().copied().map(SelectedItem::Task);
            }
            cx.emit(ListEvent::SelectionChanged);
            cx.notify();
        } else if let Some(&only) = all.first() {
            self.select(only, By::Key, cx);
        }
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub(super) fn set_suspended(&mut self, suspended: bool, cx: &mut Context<Self>) {
        if self.suspended == suspended {
            return;
        }
        self.suspended = suspended;
        if suspended {
            self.spinning = None;
        } else {
            self.sync(cx);
        }
    }

    pub fn compact(&self) -> bool {
        self.compact
    }

    pub fn toggle_compact(&mut self, cx: &mut Context<Self>) {
        self.compact = !self.compact;
        self.state.splice(0..self.entries.len(), self.entries.len());
        if let Some((i, _)) = self.selected.and_then(|item| self.index_of_item(item)) {
            self.state.scroll_to_reveal_item(i);
        }
        cx.notify();
    }

    pub fn selectable_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| matches!(e, Entry::Task { .. }))
            .count()
    }

    fn exists(&self, item: SelectedItem, cx: &Context<Self>) -> bool {
        let tasks = self.tasks.read(cx);
        match item {
            SelectedItem::Task(id) => tasks.row(id).is_some(),
            SelectedItem::Batch(id) => tasks.batch(id).is_some(),
            SelectedItem::LiveReservation(id) => tasks
                .live_reservation(id)
                .is_some_and(Tasks::is_sentinel_live_reservation),
        }
    }

    pub fn kind_filter(&self) -> KindFilter {
        self.kind_filter
    }

    pub fn set_kind_filter(&mut self, filter: KindFilter, cx: &mut Context<Self>) {
        if self.kind_filter != filter {
            self.kind_filter = filter;
            self.sync(cx);
        }
    }

    pub fn set_search(&mut self, query: String, cx: &mut Context<Self>) {
        if self.search != query {
            self.search = query;
            self.sync(cx);
        }
    }

    /// 清除搜索词与类型筛选（用于空筛选结果复位或新建任务被当前筛选隐藏时）。
    pub fn reset_filters(&mut self, cx: &mut Context<Self>) -> bool {
        let changed = self.kind_filter != KindFilter::All || !self.search.is_empty();
        if changed {
            self.kind_filter = KindFilter::All;
            self.search.clear();
            self.sync(cx);
        }
        changed
    }

    /// 主动取消选中，让右侧舞台回到新建首页。
    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.clear_multi(cx);
        self.anchor = None;
        self.wanted = None;
        self.unselected = true;
        if self.selected.take().is_some() {
            cx.emit(ListEvent::Selected {
                item: None,
                from_batch: None,
                by: By::Click,
            });
        }
        cx.notify();
    }

    pub fn search(&self) -> &str {
        &self.search
    }

    /// 当前可见的任务、批次与等待开播预约行数（搜索与类型筛选之后）。
    pub fn visible_task_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| {
                matches!(
                    entry,
                    Entry::Task { .. } | Entry::Batch(..) | Entry::LiveReservation(..)
                )
            })
            .count()
    }

    /// 选中任务 `id` 并滚到看得见；若该任务折叠在所属批次内（不在当前展开行里），也直接切换到该任务并记下所属批次以便返回。
    pub fn select(&mut self, id: TaskId, by: By, cx: &mut Context<Self>) {
        self.select_with_origin(SelectedItem::Task(id), None, by, cx);
    }

    /// 选中批次 `id` 并滚到看得见。
    pub fn select_batch(&mut self, id: BatchId, by: By, cx: &mut Context<Self>) {
        self.select_with_origin(SelectedItem::Batch(id), None, by, cx);
    }

    /// 选中等待开播的直播预约 `id` 并滚到看得见。
    pub fn select_live_reservation(
        &mut self,
        id: LiveReservationId,
        by: By,
        cx: &mut Context<Self>,
    ) {
        self.select_with_origin(SelectedItem::LiveReservation(id), None, by, cx);
    }

    /// 从批次舞台下钻进入子任务 `id` 的舞台（保留 `from_batch` 供左上 `‹ 批次名` 返回；已删除的任务忽略）。
    pub fn drill_into_task(&mut self, id: TaskId, batch_id: BatchId, cx: &mut Context<Self>) {
        if self.tasks.read(cx).row(id).is_none() {
            return;
        }
        self.select_with_origin(SelectedItem::Task(id), Some(batch_id), By::Click, cx);
    }

    fn select_with_origin(
        &mut self,
        target: SelectedItem,
        explicit_batch: Option<BatchId>,
        by: By,
        cx: &mut Context<Self>,
    ) {
        let entry = self.index_of_item(target);
        if entry.is_none() && !self.exists(target, cx) {
            self.wanted = Some((target, by));
            return;
        }
        let from_batch = explicit_batch
            .or_else(|| entry.and_then(|(_, b)| b))
            .or_else(|| match target {
                SelectedItem::Task(id) => self.tasks.read(cx).row(id).and_then(|r| r.task.batch_id),
                SelectedItem::Batch(_) | SelectedItem::LiveReservation(_) => None,
            });
        self.clear_multi(cx);
        self.wanted = None;
        self.unselected = false;
        self.selected = Some(target);
        self.anchor = self.selected();
        if let Some((index, _)) =
            entry.or_else(|| from_batch.and_then(|id| self.index_of_item(SelectedItem::Batch(id))))
        {
            self.state.scroll_to_reveal_item(index);
        }
        cx.emit(ListEvent::Selected {
            item: Some(target),
            from_batch,
            by,
        });
        cx.notify();
    }

    /// 处理点击任务行：⌘/Ctrl 逐个加减，Shift 按当前可见列表连选，普通点击单选。
    fn click_row(
        &mut self,
        id: TaskId,
        from_batch: Option<BatchId>,
        event: &ClickEvent,
        cx: &mut Context<Self>,
    ) {
        let mods = event.modifiers();
        let toggle = if cfg!(target_os = "macos") {
            mods.platform
        } else {
            mods.control
        };
        if toggle
            && self.multi.is_empty()
            && self
                .selected
                .and_then(|s| self.index_of_item(s))
                .is_none_or(|(idx, _)| !matches!(self.entries[idx], Entry::Task { .. }))
        {
            self.select_with_origin(SelectedItem::Task(id), from_batch, By::Click, cx);
            return;
        }
        if toggle {
            if self.multi.is_empty() && self.selected == Some(SelectedItem::Task(id)) {
                return;
            }
            let prev_selected = self.selected;
            if self.multi.is_empty()
                && let Some(SelectedItem::Task(prev)) = self.selected
            {
                self.multi.push(prev);
            }
            if let Some(pos) = self.multi.iter().position(|x| *x == id) {
                self.multi.remove(pos);
                if self.multi.len() == 1 {
                    let remain = self.multi.remove(0);
                    self.selected = Some(SelectedItem::Task(remain));
                    self.anchor = Some(remain);
                }
            } else {
                self.multi.push(id);
                self.selected = Some(SelectedItem::Task(id));
                self.anchor = Some(id);
            }
            cx.emit(ListEvent::SelectionChanged);
            if !self.is_multi() && self.selected != prev_selected {
                cx.emit(ListEvent::Selected {
                    item: self.selected,
                    from_batch: None,
                    by: By::List,
                });
            }
            cx.notify();
        } else if mods.shift {
            let visible: Vec<TaskId> = self
                .entries
                .iter()
                .filter_map(|e| match e {
                    Entry::Task { id: tid, .. } => Some(*tid),
                    Entry::Group(..)
                    | Entry::Batch(..)
                    | Entry::LiveReservation(..)
                    | Entry::QueueTail => None,
                })
                .collect();
            let anchor = self.anchor.or(self.selected()).unwrap_or(id);
            let a = visible.iter().position(|x| *x == anchor);
            let b = visible.iter().position(|x| *x == id);
            if let (Some(a), Some(b)) = (a, b) {
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                let range: Vec<TaskId> = visible[lo..=hi].to_vec();
                if range.len() >= 2 {
                    self.multi = range;
                    self.unselected = false;
                    self.selected = Some(SelectedItem::Task(id));
                    cx.emit(ListEvent::SelectionChanged);
                    cx.notify();
                    return;
                }
            }
            self.select_with_origin(SelectedItem::Task(id), from_batch, By::Click, cx);
        } else {
            self.select_with_origin(SelectedItem::Task(id), from_batch, By::Click, cx);
        }
    }

    /// 换到列表里的下一个可选行（`down` 为 false 时上一个）；未选中时按方向选首/末项，已在头尾时不动。
    pub fn step(&mut self, down: bool, cx: &mut Context<Self>) {
        let pick = |entry: &Entry| match *entry {
            Entry::Batch(id, _) => Some((SelectedItem::Batch(id), None)),
            Entry::LiveReservation(id) => Some((SelectedItem::LiveReservation(id), None)),
            Entry::Task { id, from_batch, .. } => Some((SelectedItem::Task(id), from_batch)),
            Entry::Group(..) | Entry::QueueTail => None,
        };
        let next = match self.selected.and_then(|item| self.index_of_item(item)) {
            Some((at, _)) if down => self.entries[at + 1..].iter().find_map(pick),
            Some((at, _)) => self.entries[..at].iter().rev().find_map(pick),
            None if down => self.entries.iter().find_map(pick),
            None => self.entries.iter().rev().find_map(pick),
        };
        if let Some((target, from_batch)) = next {
            self.select_with_origin(target, from_batch, By::Key, cx);
        }
    }

    fn index_of_item(&self, target: SelectedItem) -> Option<(usize, Option<BatchId>)> {
        self.entries
            .iter()
            .enumerate()
            .find_map(|(idx, entry)| match (*entry, target) {
                (Entry::Batch(bid, _), SelectedItem::Batch(want)) if bid == want => {
                    Some((idx, None))
                }
                (Entry::LiveReservation(rid), SelectedItem::LiveReservation(want))
                    if rid == want =>
                {
                    Some((idx, None))
                }
                (
                    Entry::Task {
                        id: tid,
                        from_batch,
                        ..
                    },
                    SelectedItem::Task(want),
                ) if tid == want => Some((idx, from_batch)),
                _ => None,
            })
    }

    fn first_selectable(&self) -> Option<SelectedItem> {
        self.entries.iter().find_map(|entry| entry.selectable())
    }

    /// 任务或批次变了：重排各行，只把变了的一段告诉虚拟列表（滚动位置不动）；选中的项不在了时换一个；有准备中或探测中的行时
    /// 让小弧转起来。
    fn sync(&mut self, cx: &mut Context<Self>) {
        let (entries, spinning_needed, keep_folded_task, empty_store, promoted_live_task) = {
            let tasks = self.tasks.read(cx);
            let empty_store = !tasks.has_workspace_items();
            let q = self.search.trim().to_lowercase();
            let entries = arrange_all(
                tasks.rows(),
                tasks.batches(),
                tasks.live_reservations(),
                self.kind_filter,
                &q,
            );
            let preparing = tasks.rows().iter().any(|row| {
                row.task.status == Status::Preparing
                    || (row.task.status == Status::Running
                        && !row.recording()
                        && row.progress_share().is_none_or(|p| p <= 0.002))
            }) || tasks.batches().iter().any(|b| {
                b.phase == BatchPhase::Previewing
                    && b.items
                        .iter()
                        .any(|i| matches!(i.probe_state, BatchProbeState::Probing))
            }) || tasks
                .live_reservations()
                .iter()
                .any(|r| tasks.is_live_reservation_probing(r.id));
            let keep_folded = match self.selected {
                Some(SelectedItem::Task(tid)) => {
                    tasks.row(tid).is_some_and(|r| r.task.batch_id.is_some())
                }
                _ => false,
            };
            let promoted_live_task = match self.selected {
                Some(SelectedItem::LiveReservation(rid)) => tasks
                    .live_reservation(rid)
                    .filter(|res| !Tasks::is_sentinel_live_reservation(res))
                    .and_then(|res| res.active_task_id)
                    .filter(|tid| tasks.row(*tid).is_some()),
                _ => None,
            };
            (
                entries,
                preparing,
                keep_folded,
                empty_store,
                promoted_live_task,
            )
        };
        if empty_store {
            self.unselected = false;
        }
        let old = std::mem::replace(&mut self.entries, entries);
        // 清理已不在当前列表中的多选项
        let before_multi = self.multi.len();
        self.multi.retain(|id| {
            self.entries
                .iter()
                .any(|e| matches!(e, Entry::Task { id: at, .. } if at == id))
        });
        if self.multi.len() == 1 {
            self.multi.clear();
        }
        if self.multi.len() != before_multi {
            cx.emit(ListEvent::SelectionChanged);
        }
        let prefix = old
            .iter()
            .zip(&self.entries)
            .take_while(|(a, b)| a == b)
            .count();
        let suffix = old[prefix..]
            .iter()
            .rev()
            .zip(self.entries[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        if prefix < old.len().max(self.entries.len()) {
            self.state.splice(
                prefix..old.len() - suffix,
                self.entries.len() - prefix - suffix,
            );
        }
        if let Some((target, by)) = self.wanted
            && self.exists(target, cx)
        {
            self.select_with_origin(target, None, by, cx);
        } else if let Some(tid) = promoted_live_task {
            // 选中的直播预约已探测开播并产出正式录制任务：用 By::Key 保持单栏 viewing 状态原地无缝接力到录制舞台
            self.select_with_origin(SelectedItem::Task(tid), None, By::Key, cx);
        } else if let Some(current) = self.selected
            && self.index_of_item(current).is_none()
            && !keep_folded_task
        {
            self.selected = successor_item(&old, &self.entries, current);
            let from_batch = self
                .selected
                .and_then(|item| self.index_of_item(item))
                .and_then(|(_, b)| b);
            cx.emit(ListEvent::Selected {
                item: self.selected,
                from_batch,
                by: By::List,
            });
        } else if self.selected.is_none() && !self.unselected {
            self.selected = self.first_selectable();
            if self.selected.is_some() {
                let from_batch = self
                    .selected
                    .and_then(|item| self.index_of_item(item))
                    .and_then(|(_, b)| b);
                cx.emit(ListEvent::Selected {
                    item: self.selected,
                    from_batch,
                    by: By::List,
                });
            }
        }
        if self.suspended || !spinning_needed || cx.reduce_motion() {
            self.spinning = None;
        } else if self.spinning.is_none() {
            self.spin_since = Instant::now();
            self.spinning = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(SEEK_FRAME).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        }
        cx.notify();
    }

    fn render_entry(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(entry) = self.entries.get(index).copied() else {
            // 虚拟列表的项数与各行在同一次更新里改，取不到即不变量被破坏
            unreachable!("虚拟列表的项数随各行一起改");
        };
        match entry {
            Entry::Group(group, count) => {
                let max_concurrent = self.tasks.read(cx).settings().max_concurrent;
                self.render_group_title(group, count, index == 0, max_concurrent, cx)
                    .into_any_element()
            }
            Entry::Batch(batch_id, group) => {
                let tasks = self.tasks.read(cx);
                let Some(batch) = tasks.batch(batch_id) else {
                    return div().into_any_element();
                };
                let members: Vec<&Row> = tasks
                    .rows()
                    .iter()
                    .filter(|r| r.task.batch_id == Some(batch_id))
                    .collect();
                let now = tasks.rate_at();
                let look = batch_look(batch, &members, now);
                let selected =
                    !self.is_multi() && self.selected == Some(SelectedItem::Batch(batch_id));
                let shown = Shown {
                    selected,
                    beside: selected && !super::single_column(window),
                    spin: self.spin_since.elapsed().as_secs_f32() / SEEK_TURN.as_secs_f32(),
                };
                self.render_batch_row(batch, group, look, shown, cx)
                    .into_any_element()
            }
            Entry::LiveReservation(res_id) => {
                let tasks = self.tasks.read(cx);
                let Some(res) = tasks.live_reservation(res_id) else {
                    return div().into_any_element();
                };
                let probing = tasks.is_live_reservation_probing(res_id);
                let selected = !self.is_multi()
                    && self.selected == Some(SelectedItem::LiveReservation(res_id));
                let shown = Shown {
                    selected,
                    beside: selected && !super::single_column(window),
                    spin: self.spin_since.elapsed().as_secs_f32() / SEEK_TURN.as_secs_f32(),
                };
                self.render_live_reservation_row(res, probing, shown, cx)
                    .into_any_element()
            }
            Entry::Task {
                id,
                group,
                from_batch,
            } => {
                let tasks = self.tasks.read(cx);
                let Some(row) = tasks.row(id) else {
                    unreachable!("各行随任务的变化重排，列表里的任务都在");
                };
                let now = tasks.rate_at();
                let pages = pages_open(tasks.rows());
                let rank = (group == Group::Queued).then(|| tasks.queue_rank(id).unwrap_or(1));
                let mut look = look(
                    row,
                    now,
                    clock::unix_now(),
                    (pages, tasks.web_pages()),
                    rank,
                );
                if let Some(bid) = from_batch
                    && let Some(batch) = tasks.batch(bid)
                {
                    look.detail = format!("{} · {}", batch.title, look.detail);
                }
                if row.task.status == Status::Done
                    && let Some(job) = tasks.latest_postprocess_job_for_task(id)
                {
                    let shown_preset = crate::toolbox::display_preset_name_by_id(
                        job.preset_id.as_deref(),
                        &job.preset_name,
                    );
                    match job.status {
                        solen_app::PipelineJobStatus::Running => {
                            let pct = f32::from(job.progress_permille.min(1000)) / 10.0;
                            look.detail = tr_format!(
                                "后处理中 · {pct:.0}% · {}",
                                "後處理中 · {pct:.0}% · {}",
                                "Processing · {pct:.0}% · {}",
                                shown_preset
                            );
                        }
                        solen_app::PipelineJobStatus::Queued => {
                            look.detail = tr_format!(
                                "排队后处理 · {}",
                                "排隊後處理 · {}",
                                "Post-process queued · {}",
                                shown_preset
                            );
                        }
                        solen_app::PipelineJobStatus::Failed => {
                            look.detail = tr_format!(
                                "后处理失败 · {}",
                                "後處理失敗 · {}",
                                "Post-process failed · {}",
                                look.detail
                            );
                        }
                        solen_app::PipelineJobStatus::Done
                        | solen_app::PipelineJobStatus::Cancelled => {}
                    }
                }
                let selected = if self.is_multi() {
                    self.multi.contains(&id)
                } else {
                    self.selected == Some(SelectedItem::Task(id))
                };
                let shown = Shown {
                    selected,
                    beside: selected && !self.is_multi() && !super::single_column(window),
                    spin: self.spin_since.elapsed().as_secs_f32() / SEEK_TURN.as_secs_f32(),
                };
                self.render_row(row, group, from_batch, look, shown, cx)
                    .into_any_element()
            }
            Entry::QueueTail => self.render_queue_tail(cx).into_any_element(),
        }
    }

    fn render_queue_tail(&self, cx: &Context<Self>) -> impl IntoElement {
        div()
            .id("queue-tail-drop")
            .h(px(14.))
            .w_full()
            .pr(px(10.))
            .rounded(px(4.))
            .drag_over::<DraggedQueued>(|style, _, _, _| {
                style.border_t_2().border_color(theme::accent())
            })
            .on_drop(cx.listener(|this, dragged: &DraggedQueued, _, cx| {
                this.tasks
                    .update(cx, |tasks, cx| tasks.move_in_queue(dragged.0, None, cx));
            }))
    }

    fn render_live_reservation_row(
        &self,
        res: &LiveReservation,
        probing: bool,
        shown: Shown,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let Shown { selected, spin, .. } = shown;
        let id = res.id;
        let failed = res.status == LiveReservationStatus::Failed;
        let color = if failed { theme::warn() } else { theme::live() };
        let title_text = super::live_stage::reservation_display_title(res);
        let source = super::live_stage::reservation_source_label(&res.url);
        let interval_text = tr_format!(
            "每 {} 秒检测",
            "每 {} 秒檢測",
            "Every {}s",
            res.poll_interval_secs
        );
        let detail = if failed {
            match res.last_error.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(err) => {
                    format!(
                        "{source} · {}",
                        super::live_stage::localize_live_reservation_error(err)
                    )
                }
                None => tr_format!(
                    "{source} · 预约已停止",
                    "{source} · 預約已停止",
                    "{source} · Reservation stopped"
                ),
            }
        } else if let Some(mins) = res.segment_minutes {
            tr_format!(
                "{source} · {interval_text} · 每 {mins} 分钟分段",
                "{source} · {interval_text} · 每 {mins} 分鐘分段",
                "{source} · {interval_text} · {mins}m split"
            )
        } else {
            format!("{source} · {interval_text}")
        };

        let now_unix = clock::unix_now();
        let (right_main, right_sub, right_color) = if probing {
            (
                tr!("检测中…", "檢測中…", "Checking…").to_owned(),
                None,
                theme::live(),
            )
        } else if failed {
            (
                tr!("已停止", "已停止", "Stopped").to_owned(),
                None,
                theme::warn(),
            )
        } else if res.status == LiveReservationStatus::Waiting && res.start_at > now_unix {
            (
                clock::local(res.start_at, "%H:%M").unwrap_or_else(|| "--:--".to_owned()),
                Some(tr!("定时开启", "定時開啟", "Starts at").to_owned()),
                theme::ink_2(),
            )
        } else {
            (
                tr!("守候中", "守候中", "Monitoring").to_owned(),
                res.last_probe_at
                    .and_then(|ts| clock::local(ts, "%H:%M"))
                    .map(|t| tr_format!("{t} 已测", "{t} 已測", "Checked {t}")),
                theme::live(),
            )
        };

        let item = div()
            .id(("live-res-row", id.0 as u64))
            .relative()
            .overflow_hidden()
            .h(px(if self.compact { 46. } else { ROW_HEIGHT }))
            .flex()
            .items_center()
            .gap(px(14.))
            .px(px(14.))
            .rounded(px(widgets::CONTROL_RADIUS))
            .cursor_pointer()
            .when(!selected, |row| row.key_context(widgets::CONTROL_CONTEXT))
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_live_reservation(id, By::Click, cx);
            }))
            .on_key_down(cx.listener(move |this, event, _, cx| {
                if !selected && widgets::is_keyboard_enter(event) {
                    cx.stop_propagation();
                    this.select_live_reservation(id, By::Key, cx);
                }
            }));
        let item = if selected {
            widgets::lit(item, Toward::Right, color)
        } else {
            item.bg(theme::alpha(theme::ink(), 0.018))
                .border_1()
                .border_color(theme::alpha(theme::ink(), 0.045))
                .hover(|s| s.bg(theme::wash()))
                .when(failed, |el| {
                    el.child(
                        div()
                            .absolute()
                            .top(px(8.))
                            .right_0()
                            .bottom(px(8.))
                            .w(px(2.))
                            .rounded_full()
                            .bg(theme::alpha(theme::warn(), 0.80)),
                    )
                })
        };
        let row_mark = Mark::LiveSentinel { failed, probing };
        div().pb(px(ROW_GAP)).pr(px(10.)).child(
            item.child(mark(row_mark, spin))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::MEDIUM)
                                .truncate()
                                .child(title_text),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .truncate()
                                .child(detail),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .items_end()
                        .gap(px(2.))
                        .text_size(px(13.))
                        .text_color(right_color)
                        .whitespace_nowrap()
                        .child(right_main)
                        .children(right_sub.map(|sub| {
                            div()
                                .text_size(px(11.))
                                .text_color(theme::ink_3())
                                .child(sub)
                        })),
                ),
        )
    }

    fn render_batch_row(
        &self,
        batch: &Batch,
        group: Group,
        look: BatchLook,
        shown: Shown,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let Shown {
            selected,
            beside,
            spin,
        } = shown;
        let id = batch.id;
        let color = if group == Group::Waiting {
            theme::warn()
        } else {
            theme::accent()
        };
        let item = div()
            .id(("batch", id.0 as u64))
            .h(px(if self.compact { 46. } else { ROW_HEIGHT }))
            .flex()
            .items_center()
            .gap(px(14.))
            .px(px(14.))
            .rounded(px(widgets::CONTROL_RADIUS))
            .cursor_pointer()
            .when(!selected, |row| row.key_context(widgets::CONTROL_CONTEXT))
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_batch(id, By::Click, cx);
            }))
            .on_key_down(cx.listener(move |this, event, _, cx| {
                if !selected && widgets::is_keyboard_enter(event) {
                    cx.stop_propagation();
                    this.select_batch(id, By::Key, cx);
                }
            }));
        let item = if selected {
            widgets::lit(item, Toward::Right, color)
        } else {
            item.bg(theme::alpha(theme::ink(), 0.018))
                .border_1()
                .border_color(theme::alpha(theme::ink(), 0.045))
                .hover(|s| s.bg(theme::wash()))
        };
        let right = match look.right {
            Right::Ask(label) if beside => div()
                .text_size(px(13.))
                .text_color(theme::warn())
                .child(label)
                .into_any_element(),
            Right::Ask(label) => Button::new(("batch-ask", id.0 as u64), label, ButtonKind::Warn)
                .size(Size::Small)
                .into_any_element(),
            Right::Text { main, sub, color } => div()
                .flex()
                .flex_col()
                .items_end()
                .gap(px(2.))
                .text_size(px(13.))
                .text_color(color)
                .whitespace_nowrap()
                .child(main)
                .children(sub.map(|sub| {
                    div()
                        .text_size(px(11.))
                        .text_color(theme::ink_3())
                        .child(sub)
                }))
                .into_any_element(),
            Right::None => div().into_any_element(),
        };
        div().pb(px(ROW_GAP)).pr(px(10.)).child(
            item.child(mark(look.mark, spin))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::MEDIUM)
                                .truncate()
                                .child(batch.title.clone()),
                        )
                        .child({
                            let mut sub_line =
                                div().flex().items_center().min_w_0().text_size(px(12.));
                            if let Some(warn_tail) = look.warn_tail {
                                sub_line = sub_line
                                    .child(
                                        div()
                                            .truncate()
                                            .text_color(theme::ink_2())
                                            .child(look.detail),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_color(theme::warn())
                                            .child(warn_tail),
                                    );
                            } else {
                                sub_line = sub_line.child(
                                    div()
                                        .truncate()
                                        .text_color(theme::ink_2())
                                        .child(look.detail),
                                );
                            }
                            sub_line
                        }),
                )
                .child(div().flex_none().child(right)),
        )
    }

    fn render_row(
        &self,
        row: &Row,
        group: Group,
        from_batch: Option<BatchId>,
        look: Look,
        shown: Shown,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let Shown {
            selected,
            beside,
            spin,
        } = shown;
        let id = row.task.id;
        let color = if group == Group::Waiting {
            theme::warn()
        } else if matches!(look.mark, Mark::Live) {
            theme::live()
        } else {
            theme::accent()
        };
        let item = div()
            .id(("task", id.0 as u64))
            .relative()
            .overflow_hidden()
            .h(px(if self.compact { 46. } else { ROW_HEIGHT }))
            .flex()
            .items_center()
            .gap(px(14.))
            .px(px(14.))
            .rounded(px(widgets::CONTROL_RADIUS))
            .cursor_pointer()
            .when(!selected, |row| row.key_context(widgets::CONTROL_CONTEXT))
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .on_click(cx.listener(move |this, event, _, cx| {
                this.click_row(id, from_batch, event, cx);
            }))
            .on_key_down(cx.listener(move |this, event, _, cx| {
                if !selected && widgets::is_keyboard_enter(event) {
                    cx.stop_propagation();
                    this.click_row(id, from_batch, &gpui_kit::ClickEvent::default(), cx);
                }
            }));
        let item = if group == Group::Queued {
            let drag_title = row.task.spec.title.clone();
            item.on_drag(DraggedQueued(id), move |_, _, _, cx| {
                cx.new(|_| DragGhost {
                    title: drag_title.clone(),
                })
            })
            .drag_over::<DraggedQueued>(|style, _, _, _| {
                style.border_t_2().border_color(theme::accent())
            })
            .on_drop(cx.listener(move |this, dragged: &DraggedQueued, _, cx| {
                if dragged.0 != id {
                    this.tasks
                        .update(cx, |tasks, cx| tasks.move_in_queue(dragged.0, Some(id), cx));
                }
            }))
        } else {
            item
        };
        // 单光源受光液面与贴底精工光刃（docs/design/ui-craft-proposal.md P0-1）：
        // - 已知进度：底层极淡潮汐漫射（无全行高竖直切线，避免 85–95% 穿字与低进度劈环）+ 贴底 2px 速度感应光刃；
        // - 未知总大小（流媒体）：底层极淡微光 + 贴底 2px 槽内定向柔光梭巡航，语义彻底区分于确定进度；
        // - 暂停态退暗静态底刃；失败/待处理态在未选中时仅于朝圆盘右侧保留 2px 克制 warn 边线。
        let liquid_overlay: Option<AnyElement> = match &row.task.status {
            Status::Running if !row.recording() => {
                let speed_bps = row.rate.bytes_per_second(self.tasks.read(cx).rate_at());
                let speed_factor =
                    ((speed_bps / (100.0 * 1024.0)).max(1.0).log10() / 3.0).clamp(0.0, 1.0) as f32;
                let p = row.progress_share().unwrap_or(0.).clamp(0.0, 1.0);
                if p > 0.002 {
                    let tip_alpha = 0.56 + speed_factor * 0.38;
                    Some(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .bottom_0()
                                    .w(relative(p))
                                    .bg(linear_gradient(
                                        90.,
                                        linear_color_stop(theme::alpha(theme::accent(), 0.085), 0.),
                                        linear_color_stop(gpui_kit::transparent_black(), 1.),
                                    )),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .right_0()
                                    .bottom_0()
                                    .h(px(2.))
                                    .bg(theme::alpha(theme::ink(), 0.06))
                                    .child(
                                        div()
                                            .relative()
                                            .h_full()
                                            .w(relative(p))
                                            .bg(linear_gradient(
                                                90.,
                                                linear_color_stop(
                                                    theme::alpha(theme::accent(), 0.42),
                                                    0.,
                                                ),
                                                linear_color_stop(
                                                    theme::alpha(theme::accent(), 0.90),
                                                    1.,
                                                ),
                                            ))
                                            .child(
                                                div()
                                                    .absolute()
                                                    .top_0()
                                                    .right_0()
                                                    .bottom_0()
                                                    .w(px(24.))
                                                    .bg(linear_gradient(
                                                        90.,
                                                        linear_color_stop(
                                                            theme::alpha(theme::core(), 0.0),
                                                            0.,
                                                        ),
                                                        linear_color_stop(
                                                            theme::alpha(theme::core(), tip_alpha),
                                                            1.,
                                                        ),
                                                    )),
                                            ),
                                    ),
                            )
                            .into_any_element(),
                    )
                } else {
                    let shuttle_w = 0.32_f32;
                    let head = ((spin * 0.72).rem_euclid(1.0) * (1.0 + shuttle_w))
                        .clamp(0.0, 1.0 + shuttle_w);
                    let left = (head - shuttle_w).max(0.0);
                    let right = head.min(1.0);
                    let vis_w = (right - left).max(0.0);
                    let peak = 0.56 + speed_factor * 0.36;
                    Some(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .bg(theme::alpha(theme::accent(), 0.03))
                            .child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .right_0()
                                    .bottom_0()
                                    .h(px(2.))
                                    .bg(theme::alpha(theme::ink(), 0.06))
                                    .child(
                                        div()
                                            .absolute()
                                            .top_0()
                                            .bottom_0()
                                            .left(relative(left))
                                            .w(relative(vis_w))
                                            .bg(linear_gradient(
                                                90.,
                                                linear_color_stop(
                                                    theme::alpha(theme::accent(), 0.0),
                                                    0.,
                                                ),
                                                linear_color_stop(
                                                    theme::alpha(theme::core(), peak),
                                                    1.,
                                                ),
                                            )),
                                    ),
                            )
                            .into_any_element(),
                    )
                }
            }
            Status::Paused => {
                let p = kept_share(row).clamp(0.0, 1.0);
                if p > 0.002 {
                    Some(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .bottom_0()
                                    .w(relative(p))
                                    .bg(linear_gradient(
                                        90.,
                                        linear_color_stop(theme::alpha(theme::accent(), 0.035), 0.),
                                        linear_color_stop(gpui_kit::transparent_black(), 1.),
                                    )),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .right_0()
                                    .bottom_0()
                                    .h(px(2.))
                                    .bg(theme::alpha(theme::ink(), 0.05))
                                    .child(
                                        div()
                                            .h_full()
                                            .w(relative(p))
                                            .bg(theme::alpha(theme::ink(), 0.24)),
                                    ),
                            )
                            .into_any_element(),
                    )
                } else {
                    None
                }
            }
            Status::Failed(_) | Status::Waiting(_) if !selected => Some(
                div()
                    .absolute()
                    .top(px(8.))
                    .right_0()
                    .bottom(px(8.))
                    .w(px(2.))
                    .rounded_full()
                    .bg(theme::alpha(theme::warn(), 0.80))
                    .into_any_element(),
            ),
            _ => None,
        };
        let item = if selected {
            widgets::lit(item, Toward::Right, color)
        } else {
            item.bg(theme::alpha(theme::ink(), 0.018))
                .border_1()
                .border_color(theme::alpha(theme::ink(), 0.045))
                .hover(|s| s.bg(theme::wash()))
        };
        let item = if let Some(overlay) = liquid_overlay {
            item.child(overlay)
        } else {
            item
        };
        let right = match look.right {
            Right::Ask(label) if beside => div()
                .text_size(px(13.))
                .text_color(theme::warn())
                .child(label)
                .into_any_element(),
            // 点了与点这一行相同：选中它，舞台上是要做的事
            Right::Ask(label) => Button::new(("ask", id.0 as u64), label, ButtonKind::Warn)
                .size(Size::Small)
                .into_any_element(),
            Right::Text { main, sub, color } => div()
                .flex()
                .flex_col()
                .items_end()
                .gap(px(2.))
                .text_size(px(13.))
                .text_color(color)
                .whitespace_nowrap()
                .child(main)
                .children(sub.map(|sub| {
                    div()
                        .text_size(px(11.))
                        .text_color(theme::ink_3())
                        .child(sub)
                }))
                .into_any_element(),
            Right::None => div().into_any_element(),
        };
        div().pb(px(ROW_GAP)).pr(px(10.)).child(
            item.child(mark(look.mark, spin))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::MEDIUM)
                                .truncate()
                                .child(row.task.spec.title.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .truncate()
                                .child(look.detail),
                        ),
                )
                .child(div().flex_none().child(right)),
        )
    }
}

/// 一行此刻怎么画。
#[derive(Clone, Copy)]
struct Shown {
    selected: bool,
    /// 选中且舞台正显示在右边：要做的事在舞台上，行上不再给按钮
    beside: bool,
    /// 准备中的小弧转到哪（整圈为 1）
    spin: f32,
}

impl Render for TaskList {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let filtered_empty = {
            let tasks = self.tasks.read(cx);
            self.entries.is_empty() && tasks.has_workspace_items()
        };
        if filtered_empty {
            return div()
                .relative()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.))
                .px(px(20.))
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(theme::ink_3())
                        .child(tr!("没有匹配的任务", "沒有符合的任務", "No matching tasks")),
                )
                .child(
                    Button::new(
                        "clear-list-filters",
                        tr!("清除筛选", "清除篩選", "Clear filters"),
                        crate::widgets::Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ListEvent::ClearFilters))),
                );
        }
        div()
            .relative()
            .size_full()
            .child(
                list(
                    self.state.clone(),
                    cx.processor(|this, index, window, cx| this.render_entry(index, window, cx)),
                )
                .size_full()
                .pb(px(8.)),
            )
            .vertical_scrollbar(&self.state)
    }
}

impl TaskList {
    /// 组标题：组名与里面的任务数；等你处理的组名为警告色；排队中右边带「同时 N 个 ▾」。
    fn render_group_title(
        &self,
        group: Group,
        count: usize,
        first: bool,
        max_concurrent: u8,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .pl(px(14.))
            .pr(px(24.))
            .pt(px(if first { 10. } else { 16. }))
            .pb(px(6.))
            .text_size(px(11.))
            .text_color(theme::ink_3())
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(8.))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if group == Group::Waiting {
                                theme::warn()
                            } else if group == Group::LiveSentinel {
                                theme::live()
                            } else {
                                theme::alpha(theme::ink(), 0.8)
                            })
                            .child(group.title()),
                    )
                    .child(count.to_string()),
            )
            .children((group == Group::Queued).then(|| {
                div()
                    .id("queue-concurrent-btn")
                    .relative()
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::wash())
                    .text_size(px(11.))
                    .text_color(theme::ink_2())
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ListEvent::OpenConcurrency)))
                    .child(tr_format!(
                        "同时 {max_concurrent} 个 ▾",
                        "同時 {max_concurrent} 個 ▾",
                        "Max {max_concurrent} ▾"
                    ))
                    .child(widgets::anchor_probe(&self.anchors, "queue-concurrent-btn"))
            }))
    }
}

/// 匹配搜索关键词（任务名、来源主机、文件名）。
fn matches_search(row: &Row, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    row.task.spec.title.to_lowercase().contains(query)
        || row.file_name.to_lowercase().contains(query)
        || format::task_source(&row.task.spec)
            .to_lowercase()
            .contains(query)
}

/// 计算已开始或预览态批次此刻所属的列表分组。
pub(super) fn batch_group(batch: &Batch, members: &[&Row]) -> Group {
    if batch.phase == BatchPhase::Previewing {
        return Group::Waiting;
    }
    if members.is_empty() {
        return Group::Done;
    }
    if members.iter().all(|r| r.task.status == Status::Done) {
        return Group::Done;
    }
    let has_running = members
        .iter()
        .any(|r| r.discarding || matches!(r.task.status, Status::Running | Status::Preparing));
    let has_queued = members.iter().any(|r| r.task.status == Status::Queued);
    let has_paused = members.iter().any(|r| r.task.status == Status::Paused);
    let has_need = members.iter().any(|r| r.needs_user());
    // 其余条目都完成、只剩需要处理的失败或询问项（无运行、排队或已暂停项）时，批次行整体移入「等你处理」（稿 B3）
    if !has_running && !has_queued && !has_paused && has_need {
        return Group::Waiting;
    }
    if has_running {
        Group::Active
    } else if has_queued {
        Group::Queued
    } else {
        Group::Paused
    }
}

/// 按组、组内按各自的顺序排好的各行（见 [`Group`]），不含批次与直播预约时使用。
fn arrange(rows: &[Row]) -> Vec<Entry> {
    arrange_all(rows, &[], &[], KindFilter::All, "")
}

/// 同时对独立任务、批次（含「等你处理」单条浮出联动及搜索匹配展开）与等待开播的直播预约分组排序。
fn arrange_all(
    all_rows: &[Row],
    batches: &[Batch],
    live_reservations: &[LiveReservation],
    filter: KindFilter,
    query: &str,
) -> Vec<Entry> {
    #[derive(Clone, Copy)]
    enum BucketItem<'a> {
        Task {
            row: &'a Row,
            from_batch: Option<BatchId>,
        },
        Batch {
            batch: &'a Batch,
            min_queue_pos: i64,
            latest_done: Option<i64>,
            latest_since: u64,
        },
    }

    let mut groups: [Vec<BucketItem<'_>>; 5] = Default::default();
    let idx_of = |g: Group| match g {
        Group::Waiting => 0,
        Group::Active => 1,
        Group::Queued => 2,
        Group::Paused => 3,
        Group::Done => 4,
        Group::LiveSentinel => unreachable!("直播预约独立成组"),
    };

    // 1. 先处理批次及其子任务
    for batch in batches {
        let members: Vec<&Row> = all_rows
            .iter()
            .filter(|r| r.task.batch_id == Some(batch.id))
            .collect();
        let b_group = batch_group(batch, &members);
        let batch_matches_query = query.is_empty()
            || batch.title.to_ascii_lowercase().contains(query)
            || (batch.phase == BatchPhase::Previewing
                && batch.items.iter().any(|item| {
                    item.display_title().to_ascii_lowercase().contains(query)
                        || item.raw_text.to_ascii_lowercase().contains(query)
                }));
        if filter.matches_batch(batch, &members) && batch_matches_query {
            let min_queue_pos = members
                .iter()
                .filter(|r| r.task.status == Status::Queued)
                .map(|r| r.task.queue_pos)
                .min()
                .unwrap_or(i64::MAX);
            let latest_done = members.iter().filter_map(|r| r.task.finished_at).max();
            let latest_since = members
                .iter()
                .map(|r| r.since)
                .max()
                .unwrap_or(batch.created_at.max(0) as u64);
            groups[idx_of(b_group)].push(BucketItem::Batch {
                batch,
                min_queue_pos,
                latest_done,
                latest_since,
            });
        }

        // 当批次本身不在「等你处理」组时，其需要用户处理的子任务同时单独浮出在「等你处理」组（稿 B2）；
        // 搜索非空时，命中搜索词的子任务也在对应分组中浮出以便直接定位。
        for row in &members {
            if !filter.matches(row) {
                continue;
            }
            let r_group = Group::of(row);
            let float_waiting = b_group != Group::Waiting && r_group == Group::Waiting;
            let float_search = !query.is_empty() && matches_search(row, query);
            if (float_waiting && matches_search(row, query)) || float_search {
                groups[idx_of(r_group)].push(BucketItem::Task {
                    row,
                    from_batch: Some(batch.id),
                });
            }
        }
    }

    // 2. 处理不属于任何现存批次的独立任务
    for row in all_rows {
        if row
            .task
            .batch_id
            .is_some_and(|bid| batches.iter().any(|b| b.id == bid))
        {
            continue;
        }
        if !filter.matches(row) || !matches_search(row, query) {
            continue;
        }
        let g = Group::of(row);
        groups[idx_of(g)].push(BucketItem::Task {
            row,
            from_batch: None,
        });
    }

    // 3. 各组内部排序
    groups[0].sort_by_key(|item| {
        let since = match item {
            BucketItem::Task { row, .. } => row.since,
            BucketItem::Batch { latest_since, .. } => *latest_since,
        };
        std::cmp::Reverse(since)
    });
    groups[2].sort_by_key(|item| match item {
        BucketItem::Task { row, .. } => (row.task.queue_pos, row.task.id.0),
        BucketItem::Batch {
            batch,
            min_queue_pos,
            ..
        } => (*min_queue_pos, batch.id.0),
    });
    groups[4].sort_by_key(|item| match item {
        BucketItem::Task { row, .. } => (
            !row.task.seeding,
            row.task.finished_at.is_none(),
            std::cmp::Reverse(row.task.finished_at),
        ),
        BucketItem::Batch { latest_done, .. } => {
            (true, latest_done.is_none(), std::cmp::Reverse(*latest_done))
        }
    });

    let mut live_bucket: Vec<&LiveReservation> =
        if matches!(filter, KindFilter::All | KindFilter::Live) {
            live_reservations
                .iter()
                .filter(|res| Tasks::is_sentinel_live_reservation(res))
                .filter(|res| {
                    query.is_empty()
                        || res.title.to_lowercase().contains(query)
                        || res.url.to_lowercase().contains(query)
                })
                .collect()
        } else {
            Vec::new()
        };
    live_bucket.sort_by_key(|res| std::cmp::Reverse(res.id.0));

    let mut entries = Vec::new();
    for (group, bucket) in [
        Group::Waiting,
        Group::Active,
        Group::Queued,
        Group::Paused,
        Group::Done,
    ]
    .into_iter()
    .zip(groups)
    {
        if group == Group::Active && !live_bucket.is_empty() {
            entries.push(Entry::Group(Group::LiveSentinel, live_bucket.len()));
            for res in &live_bucket {
                entries.push(Entry::LiveReservation(res.id));
            }
        }
        if bucket.is_empty() {
            continue;
        }
        entries.push(Entry::Group(group, bucket.len()));
        for item in &bucket {
            match *item {
                BucketItem::Batch { batch, .. } => entries.push(Entry::Batch(batch.id, group)),
                BucketItem::Task { row, from_batch } => entries.push(Entry::Task {
                    id: row.task.id,
                    group,
                    from_batch,
                }),
            }
        }
        let queued_tasks = bucket
            .iter()
            .filter(|i| matches!(i, BucketItem::Task { .. }))
            .count();
        if group == Group::Queued && queued_tasks >= 2 {
            entries.push(Entry::QueueTail);
        }
    }
    entries
}

/// 等你处理的任务与要做的事，按列表里的顺序。
pub fn waiting(rows: &[Row]) -> impl Iterator<Item = (&Row, String)> {
    arrange(rows).into_iter().filter_map(|entry| {
        let Entry::Task {
            id,
            group: Group::Waiting,
            ..
        } = entry
        else {
            return None;
        };
        let row = rows.iter().find(|row| row.task.id == id)?;
        let ask = match &row.task.status {
            Status::Waiting(ask) => ask_label(*ask, offer(row)).to_owned(),
            Status::Failed(failure) => format::failure(failure.kind).reason.to_owned(),
            _ => tr!("放弃未完成", "放棄未完成", "Discard incomplete").to_owned(),
        };
        Some((row, ask))
    })
}

/// 等用户的任务的可选项；已不在时为 None。
fn offer(row: &Row) -> Option<&Offer> {
    match &row.preparation {
        Some(Stage::Asking(offer)) => Some(offer),
        _ => None,
    }
}

#[cfg(test)]
fn successor(old: &[Entry], new: &[Entry], gone: TaskId) -> Option<TaskId> {
    match successor_item(old, new, SelectedItem::Task(gone)) {
        Some(SelectedItem::Task(id)) => Some(id),
        _ => None,
    }
}

/// 选中的对象 `gone` 不在了（放弃、移除）时换选哪个：原来同组里它后面还在的第一个，没有时为它前面还在的最近一个；
/// 组里都不在了时为「进行中」的第一个，再没有时为列表里的第一个。
fn successor_item(old: &[Entry], new: &[Entry], gone: SelectedItem) -> Option<SelectedItem> {
    let entry_group = |entry: &Entry| match *entry {
        Entry::Batch(id, g) => Some((SelectedItem::Batch(id), g)),
        Entry::LiveReservation(id) => {
            Some((SelectedItem::LiveReservation(id), Group::LiveSentinel))
        }
        Entry::Task { id, group, .. } => Some((SelectedItem::Task(id), group)),
        Entry::Group(..) | Entry::QueueTail => None,
    };
    let present = |item: &SelectedItem| {
        new.iter()
            .any(|entry| entry.selectable().as_ref() == Some(item))
    };
    let in_group = |group: Group| -> Vec<SelectedItem> {
        old.iter()
            .filter_map(|entry| match entry_group(entry) {
                Some((item, at)) if at == group => Some(item),
                _ => None,
            })
            .collect()
    };
    let group = old.iter().find_map(|entry| match entry_group(entry) {
        Some((item, g)) if item == gone => Some(g),
        _ => None,
    });
    if let Some(group) = group {
        let siblings = in_group(group);
        let at = siblings.iter().position(|item| *item == gone).unwrap_or(0);
        let after = siblings[at..].iter().find(|item| present(item));
        let before = siblings[..at].iter().rev().find(|item| present(item));
        if let Some(item) = after.or(before) {
            return Some(*item);
        }
    }
    let first_in = |group: Option<Group>| {
        new.iter().find_map(|entry| match entry_group(entry) {
            Some((item, at)) if group.is_none_or(|g| at == g) => Some(item),
            _ => None,
        })
    };
    first_in(Some(Group::Active)).or_else(|| first_in(None))
}

/// 开着内置网页的任务数：准备到在网页里找流的，与停在网页上等用户的。
fn pages_open(rows: &[Row]) -> usize {
    rows.iter()
        .filter(|row| {
            matches!(
                (&row.task.status, &row.preparation),
                (Status::Preparing, Some(Stage::Working(Step::Page { .. })))
                    | (Status::Waiting(Ask::Page(_)), Some(_))
                    | (Status::Paused | Status::Failed(_), Some(Stage::Asking(_)))
            )
        })
        .count()
}

/// 行首的小环。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Mark {
    /// 准备中：一小段弧绕行
    Seeking,
    /// 等用户处理：警告色虚线圈加圆点
    Needs,
    /// 排队中：灰环加一圈点线
    Queued,
    /// 进度环：比例（0 到 1）与颜色
    Progress(f32, Hsla),
    /// 直播录制：直播色圈加实心点
    Live,
    /// 等待开播守候环：血月双层脉冲小环（失败时切警告虚线环，手动检测时旋转直播弧）
    LiveSentinel { failed: bool, probing: bool },
    /// 整圈：做种为 `deep`
    Full(Hsla),
    /// 已完成：低饱和主色微勾环
    Done,
    /// 批次预览等你确认：两道同心警告虚线环加圆点（稿 B1 `M.batchNeed`）
    BatchNeed,
    /// 批次已开始：外层细环 + 内层进度环（稿 B2 / B3 `M.batch`）
    Batch(f32, Hsla),
}

/// 行的右边一栏。
#[derive(Debug, Clone, PartialEq)]
enum Right {
    /// 一行字，下面可以再有一行小字
    Text {
        main: String,
        sub: Option<String>,
        color: Hsla,
    },
    /// 等用户：小的警告按钮；舞台正显示在右边时是文字
    Ask(&'static str),
    None,
}

/// 一行的样子：行首、第二行与右边。
#[derive(Debug, Clone, PartialEq)]
struct Look {
    mark: Mark,
    detail: String,
    right: Right,
}

/// 批次行的样子：第二行末尾可选单独着警告色的待处理或失败计数（见 `0.7.0.md` 2.4）。
#[derive(Debug, Clone, PartialEq)]
struct BatchLook {
    mark: Mark,
    detail: String,
    warn_tail: Option<String>,
    right: Right,
}

fn batch_look(batch: &Batch, members: &[&Row], now: Instant) -> BatchLook {
    if batch.phase == BatchPhase::Previewing {
        let total = batch.items.len();
        let done_probing = batch
            .items
            .iter()
            .filter(|i| !matches!(i.probe_state, BatchProbeState::Probing))
            .count();
        let detail = if done_probing < total {
            tr_format!(
                "{total} 条 · 探测中 {done_probing} / {total}",
                "{total} 條 · 探測中 {done_probing} / {total}",
                "{total} items · Probing {done_probing} / {total}"
            )
        } else {
            let checked = batch.items.iter().filter(|i| i.checked).count();
            tr_format!(
                "{total} 条 · 已勾选 {checked} 项",
                "{total} 條 · 已勾選 {checked} 項",
                "{total} items · {checked} checked"
            )
        };
        return BatchLook {
            mark: Mark::BatchNeed,
            detail,
            warn_tail: None,
            right: Right::Ask(tr!("确认", "確認", "Confirm")),
        };
    }

    let total = members.len();
    let mut done = 0usize;
    let mut running = 0usize;
    let mut queued = 0usize;
    let mut waiting_cnt = 0usize;
    let mut failed_cnt = 0usize;
    let mut total_rate = 0.0f64;
    let mut remaining = Some(Duration::ZERO);
    let mut done_bytes = 0u64;
    let mut shares = Vec::new();

    for row in members {
        match &row.task.status {
            Status::Done => done += 1,
            Status::Running | Status::Preparing => {
                running += 1;
                total_rate += row.rate.bytes_per_second(now);
                if let Some(sh) = row.progress_share() {
                    shares.push(sh);
                }
            }
            Status::Queued => queued += 1,
            Status::Waiting(_) | Status::DiscardUnfinished => waiting_cnt += 1,
            Status::Failed(_) => failed_cnt += 1,
            Status::Paused => {}
        }
        if row.task.status == Status::Done {
            if let Some(res) = &row.task.result {
                done_bytes += res.bytes;
            }
        } else {
            remaining = remaining
                .zip(super::multi::row_eta(row, now))
                .map(|(a, b)| a.max(b));
        }
    }
    let progress = if total == 0 {
        1.0
    } else {
        let partial: f32 = shares.iter().sum();
        ((done as f32 + partial) / total as f32).clamp(0.0, 1.0)
    };
    let group = batch_group(batch, members);

    match group {
        Group::Done => {
            let mut detail =
                tr_format!("{total} 项已完成", "{total} 項已完成", "{total} completed");
            if done_bytes > 0 {
                detail = format!("{detail} · {}", format::bytes(done_bytes));
            }
            let latest = members
                .iter()
                .filter_map(|r| r.task.finished_at)
                .max()
                .and_then(clock::day);
            BatchLook {
                mark: Mark::Batch(1.0, theme::alpha(theme::ink(), 0.34)),
                detail,
                warn_tail: None,
                right: latest.map_or(Right::None, |main| Right::Text {
                    main,
                    sub: None,
                    color: theme::ink_2(),
                }),
            }
        }
        Group::Waiting => {
            let need_part = if failed_cnt > 0 && waiting_cnt == 0 {
                tr_format!(
                    "{failed_cnt} 项失败",
                    "{failed_cnt} 項失敗",
                    "{failed_cnt} failed"
                )
            } else {
                let n = failed_cnt + waiting_cnt;
                tr_format!("{n} 个等你", "{n} 個等你", "{n} waiting")
            };
            let right_main = if failed_cnt > 0 && waiting_cnt == 0 {
                tr_format!(
                    "失败 {failed_cnt}",
                    "失敗 {failed_cnt}",
                    "Failed {failed_cnt}"
                )
            } else {
                tr_format!("等你 {}", "等你 {}", "Waiting {}", failed_cnt + waiting_cnt)
            };
            BatchLook {
                mark: Mark::Batch(progress.max(0.04), theme::warn()),
                detail: tr_format!(
                    "{done} / {total} 完成 · ",
                    "{done} / {total} 完成 · ",
                    "{done} / {total} done · "
                ),
                warn_tail: Some(need_part),
                right: Right::Text {
                    main: right_main,
                    sub: None,
                    color: theme::warn(),
                },
            }
        }
        Group::Active => {
            let mut parts = vec![tr_format!(
                "{done} / {total} 完成",
                "{done} / {total} 完成",
                "{done} / {total} done"
            )];
            if running > 0 {
                parts.push(tr_format!(
                    "{running} 下载中",
                    "{running} 下載中",
                    "{running} active"
                ));
            }
            let need = waiting_cnt + failed_cnt;
            let (detail, warn_tail) = if need > 0 {
                (
                    format!("{} · ", parts.join(" · ")),
                    Some(tr_format!(
                        "{need} 个等你",
                        "{need} 個等你",
                        "{need} waiting"
                    )),
                )
            } else {
                (parts.join(" · "), None)
            };
            let eta = remaining
                .filter(|left| !left.is_zero())
                .map(|left| tr_format!("剩 {}", "剩 {}", "{} left", format::duration(left)));
            BatchLook {
                mark: Mark::Batch(progress.max(0.05), theme::accent()),
                detail,
                warn_tail,
                right: Right::Text {
                    main: format!("{}/s", format::bytes(total_rate as u64)),
                    sub: eta,
                    color: theme::ink(),
                },
            }
        }
        Group::Queued => {
            let need = waiting_cnt + failed_cnt;
            let base = tr_format!(
                "{done} / {total} 完成 · {queued} 排队中",
                "{done} / {total} 完成 · {queued} 排隊中",
                "{done} / {total} done · {queued} queued"
            );
            let (detail, warn_tail) = if need > 0 {
                (
                    format!("{base} · "),
                    Some(tr_format!(
                        "{need} 个等你",
                        "{need} 個等你",
                        "{need} waiting"
                    )),
                )
            } else {
                (base, None)
            };
            BatchLook {
                mark: Mark::Batch(progress, theme::ink_3()),
                detail,
                warn_tail,
                right: Right::Text {
                    main: tr!("排队中", "排隊中", "Queued").to_owned(),
                    sub: None,
                    color: theme::ink_2(),
                },
            }
        }
        Group::LiveSentinel => unreachable!("批次不会进入等待开播分组"),
        Group::Paused => {
            let need = waiting_cnt + failed_cnt;
            let base = tr_format!(
                "{done} / {total} 完成 · 已暂停",
                "{done} / {total} 完成 · 已暫停",
                "{done} / {total} done · Paused"
            );
            let (detail, warn_tail) = if need > 0 {
                (
                    format!("{base} · "),
                    Some(tr_format!(
                        "{need} 个等你",
                        "{need} 個等你",
                        "{need} waiting"
                    )),
                )
            } else {
                (base, None)
            };
            BatchLook {
                mark: Mark::Batch(progress, theme::alpha(theme::ink(), 0.5)),
                detail,
                warn_tail,
                right: Right::Text {
                    main: tr!("已暂停", "已暫停", "Paused").to_owned(),
                    sub: None,
                    color: theme::ink_2(),
                },
            }
        }
    }
}
/// 任务 `row` 在列表里的样子；`now` 为算速度的时刻，`unix` 为此刻的 Unix 秒，`pages` 为开着的内置网页数与上限。
fn look(row: &Row, now: Instant, unix: i64, pages: (usize, u8), queue_rank: Option<u32>) -> Look {
    let source = format::task_source(&row.task.spec);
    let text = |main: String| Right::Text {
        main,
        sub: None,
        color: theme::ink_2(),
    };
    if row.discarding {
        return Look {
            mark: Mark::Progress(0., theme::alpha(theme::ink(), 0.34)),
            detail: tr_format!(
                "{source} · 放弃中",
                "{source} · 放棄中",
                "{source} · Discarding"
            ),
            right: Right::None,
        };
    }
    match &row.task.status {
        Status::Preparing => {
            let step = match &row.preparation {
                Some(Stage::Working(step)) => Some(step),
                _ => None,
            };
            let right = match step {
                Some(Step::Page { .. }) => text(tr_format!(
                    "网页 {} / {}",
                    "網頁 {} / {}",
                    "Pages {} / {}",
                    pages.0,
                    pages.1
                )),
                _ => text(pasted_ago(unix - row.task.created_at)),
            };
            Look {
                mark: Mark::Seeking,
                detail: step.map_or_else(
                    || tr!("准备中", "準備中", "Preparing").to_owned(),
                    step_text,
                ),
                right,
            }
        }
        Status::Waiting(ask) => {
            let offer = offer(row);
            Look {
                mark: Mark::Needs,
                detail: format!("{source} · {}", asking(*ask, offer)),
                right: Right::Ask(ask_label(*ask, offer)),
            }
        }
        Status::Running if row.recording() => {
            let amount = Amount::of(row).unwrap_or_default();
            Look {
                mark: Mark::Live,
                detail: tr_format!(
                    "{source} · 录制中 · {}",
                    "{source} · 錄製中 · {}",
                    "{source} · Recording · {}",
                    format::bytes(amount.bytes)
                ),
                right: Right::Text {
                    main: format::clock(amount.duration),
                    sub: Some(tr!("已录", "已錄", "Recorded").to_owned()),
                    color: theme::ink(),
                },
            }
        }
        Status::Running => {
            let fraction = row.progress_share().unwrap_or(0.);
            let parts = [Some(source), Some(kind(row)), running_amount(row)];
            // 写出（不联网）时环换成日冕核心的颜色
            let color = if row.written_share().is_some() {
                theme::core()
            } else {
                theme::accent()
            };
            Look {
                mark: Mark::Progress(fraction, color),
                detail: join(parts),
                right: speed(row, now),
            }
        }
        Status::Queued => {
            let size = FileAmount::of(row)
                .and_then(|a| a.total.or((a.bytes > 0).then_some(a.bytes)))
                .or_else(|| row.task.spec.file().and_then(|f| f.expected.length))
                .map(|bytes| tr_format!("约 {}", "約 {}", "≈ {}", format::bytes(bytes)));
            let rank = queue_rank.unwrap_or(1);
            Look {
                mark: Mark::Queued,
                detail: join([Some(source), Some(kind(row)), size]),
                right: text(tr_format!("第 {rank} 位", "第 {rank} 位", "#{rank}")),
            }
        }
        Status::Paused => {
            let fraction = kept_share(row);
            let amount = if row.task.spec.pending().is_some() {
                Some(tr!("继续时重新准备", "繼續時重新準備", "Recheck on resume").to_owned())
            } else {
                kept_amount(row)
            };
            let right_label = if row.resuming {
                tr!("正在继续", "正在繼續", "Resuming").to_owned()
            } else if row.replacing_source {
                tr!("核对中", "核對中", "Verifying").to_owned()
            } else if row.logging_in() {
                tr!("取址中", "取址中", "Refreshing").to_owned()
            } else if let Some(ts) = row.task.scheduled_at {
                let time_str = clock::local(ts, "%H:%M").unwrap_or_else(|| "--:--".to_owned());
                tr_format!("定时 {time_str}", "定時 {time_str}", "At {time_str}")
            } else {
                tr!("已暂停", "已暫停", "Paused").to_owned()
            };
            Look {
                mark: Mark::Progress(fraction, theme::alpha(theme::ink(), 0.5)),
                detail: join([Some(source), Some(kind(row)), amount]),
                right: text(right_label),
            }
        }
        Status::Failed(failure) => {
            let expired = failure.kind != solen_app::FailureKind::Status(403)
                && solen_app::is_expired_download(&row.task);
            let text = format::failure(failure.kind);
            let reason = if expired {
                tr!("地址过期", "位址過期", "Link expired").to_owned()
            } else {
                text.reason.to_owned()
            };
            let kept = kept_amount(row).map(|amount| {
                if expired {
                    tr_format!("已下 {amount}", "已下 {amount}", "Kept {amount}")
                } else {
                    tr_format!("已下载 {amount}", "已下載 {amount}", "Downloaded {amount}")
                }
            });
            Look {
                mark: Mark::Needs,
                detail: join([Some(source), Some(reason), kept]),
                right: Right::Text {
                    main: if row.resuming {
                        tr!("正在继续", "正在繼續", "Resuming").to_owned()
                    } else if row.replacing_source {
                        tr!("核对中", "核對中", "Verifying").to_owned()
                    } else if row.logging_in() {
                        if expired {
                            tr!("取址中", "取址中", "Refreshing").to_owned()
                        } else {
                            tr!("登录中", "登入中", "Signing in").to_owned()
                        }
                    } else if expired {
                        tr!("过期", "過期", "Expired").to_owned()
                    } else {
                        text.short
                    },
                    sub: None,
                    color: theme::warn(),
                },
            }
        }
        Status::DiscardUnfinished => Look {
            mark: Mark::Needs,
            detail: tr_format!(
                "{source} · 放弃未完成，需要再次放弃",
                "{source} · 放棄未完成，需要再次放棄",
                "{source} · Discard incomplete. Try again."
            ),
            right: Right::None,
        },
        Status::Done if row.task.seeding => {
            let progress = row.torrent_progress.as_ref();
            let uploaded = progress.map_or_else(String::new, |progress| {
                tr_format!(
                    " · 已上传 {} · 分享率 {}",
                    " · 已上傳 {} · 分享率 {}",
                    " · Uploaded {} · Ratio {}",
                    format::bytes(progress.uploaded),
                    format::ratio(progress.uploaded, progress.wanted)
                )
            });
            Look {
                mark: Mark::Full(theme::deep()),
                detail: format!("BT{uploaded}"),
                right: progress.map_or(Right::None, |progress| {
                    text(format!("↑ {}/s", format::bytes(progress.upload_rate)))
                }),
            }
        }
        Status::Done => Look {
            mark: Mark::Done,
            detail: row.task.result.as_ref().map_or_else(
                || row.file_name.clone(),
                |result| finished_text(&row.task.spec, result),
            ),
            right: row
                .task
                .finished_at
                .and_then(clock::day)
                .map_or(Right::None, text),
        },
    }
}

/// 准备中的一步。
fn step_text(step: &Step) -> String {
    match step {
        Step::Identifying => tr!("正在识别地址", "正在識別位址", "Checking link").to_owned(),
        Step::Resolving { .. } => tr!("正在解析网页", "正在解析網頁", "Resolving page").to_owned(),
        Step::Installing {
            name, name_i18n, ..
        } => {
            let name = crate::i18n::plugin(name, name_i18n);
            tr_format!("正在安装 {name}", "正在安裝 {name}", "Installing {name}")
        }
        Step::Metadata(progress) => tr_format!(
            "正在获取种子信息 · {} 个节点",
            "正在獲取種子資訊 · {} 個節點",
            "Getting metadata · Peers {}",
            progress.peers
        ),
        Step::PageQueued { ahead: 0, .. } => {
            tr!("等待网页", "等待網頁", "Waiting for browser").to_owned()
        }
        Step::PageQueued { ahead, .. } => tr_format!(
            "等待网页 · 前面 {ahead} 个",
            "等待網頁 · 前面 {ahead} 個",
            "Waiting for browser · {ahead} ahead"
        ),
        Step::Page { found: 0 } => tr!(
            "正在网页中查找视频流",
            "正在網頁中查找影音串流",
            "Looking for streams"
        )
        .to_owned(),
        Step::Page { found } => tr_format!(
            "正在网页中查找视频流 · 找到 {found} 条",
            "正在網頁中查找影音串流 · 找到 {found} 條",
            "Looking for streams · {found} found"
        ),
        Step::Probing => tr!("正在检测视频流", "正在檢測影音串流", "Checking streams").to_owned(),
        Step::Starting => tr!("正在开始下载", "正在開始下載", "Starting download").to_owned(),
    }
}

/// 等用户的任务在等什么；可选项还在时写出有几个可选的。
fn asking(ask: Ask, offer: Option<&Offer>) -> String {
    match (ask, offer) {
        (Ask::Quality, Some(Offer::Quality(probe))) => {
            let count = probe
                .master
                .as_ref()
                .map_or(1, |master| master.variants.len());
            tr_format!(
                "找到 {count} 档清晰度",
                "找到 {count} 檔解析度",
                "Quality options · {count}"
            )
        }
        (Ask::Quality, Some(Offer::WebQuality(resolved))) => {
            tr_format!(
                "找到 {} 档画质",
                "找到 {} 檔畫質",
                "Quality options · {}",
                resolved.choices.len()
            )
        }
        (Ask::Quality, _) => tr!("等待选择画质", "等待選擇畫質", "Choose quality").to_owned(),
        (Ask::Files, Some(Offer::Files { info, .. })) => {
            tr_format!("{} 个文件", "{} 個檔案", "Files · {}", info.files.len())
        }
        (Ask::Files, _) => tr!("等待选择文件", "等待選擇檔案", "Choose files").to_owned(),
        (Ask::Stream, Some(Offer::Streams(streams))) => {
            tr_format!(
                "找到 {} 个媒体候选",
                "找到 {} 個媒體候選",
                "Media candidates · {}",
                streams.len()
            )
        }
        (Ask::Stream, _) => tr!("等待选择媒体", "等待選擇媒體", "Select media").to_owned(),
        (Ask::Confirm, _) => tr!("开始前确认", "開始前確認", "Confirm before starting").to_owned(),
        (Ask::Page(_), Some(Offer::Browsing(_))) => tr!(
            "在网页中选择视频",
            "在網頁中選擇影片",
            "Choose a video on the page"
        )
        .to_owned(),
        (Ask::Page(PageAsk::Challenge), _) => tr!(
            "网站要求人机验证",
            "網站要求人機驗證",
            "Human verification required"
        )
        .to_owned(),
        (Ask::Page(PageAsk::Login), _) => {
            tr!("网站要求登录", "網站要求登入", "This site requires sign-in").to_owned()
        }
        (Ask::Page(PageAsk::Play), _) => tr!(
            "网页中未找到视频，需要点击播放",
            "網頁中未找到影片，需要按一下播放",
            "No video found. Play the video on the page."
        )
        .to_owned(),
        (Ask::Components, Some(Offer::Components(offer))) => {
            tr_format!(
                "需要安装 {}",
                "需要安裝 {}",
                "Requires {}",
                crate::i18n::plugin(&offer.name, &offer.name_i18n)
            )
        }
        (Ask::Components, _) => tr!("需要安装插件", "需要安裝外掛", "Plugin required").to_owned(),
        (Ask::Duplicate, _) => {
            tr!("已有同名文件", "已有同名檔案", "File already exists").to_owned()
        }
        (Ask::AccountRequired, Some(Offer::AccountRequired(offer))) => tr_format!(
            "需要登录 · {}",
            "需要登入 · {}",
            "Sign-in required · {}",
            crate::i18n::plugin(&offer.name, &offer.name_i18n)
        ),
        (Ask::AccountRequired, _) => tr!("需要登录", "需要登入", "Sign-in required").to_owned(),
    }
}

/// 等用户的任务右边的按钮。
fn ask_label(ask: Ask, offer: Option<&Offer>) -> &'static str {
    match ask {
        Ask::Page(_) if matches!(offer, Some(Offer::Browsing(_))) => {
            tr!("选择视频", "選擇影片", "Choose video")
        }
        Ask::Quality => tr!("选画质", "選畫質", "Choose quality"),
        Ask::Files => tr!("选文件", "選檔案", "Choose files"),
        Ask::Stream => tr!("选择媒体", "選擇媒體", "Select media"),
        Ask::Confirm => tr!("确认", "確認", "Confirm"),
        Ask::Page(PageAsk::Challenge) => tr!("验证", "驗證", "Verify"),
        Ask::Page(PageAsk::Login) => tr!("登录", "登入", "Sign in"),
        Ask::Page(PageAsk::Play) => tr!("播放", "播放", "Play"),
        Ask::Components => tr!("安装插件", "安裝外掛", "Install plugin"),
        Ask::Duplicate => tr!("处理重名", "處理重名", "Resolve"),
        Ask::AccountRequired => tr!("去登录", "去登入", "Sign in"),
    }
}

/// 粘贴了多久（`seconds` 秒）：一分钟内写「刚刚粘贴」。
fn pasted_ago(seconds: i64) -> String {
    match seconds {
        ..60 => tr!("刚刚粘贴", "剛剛貼上", "Just pasted").to_owned(),
        60..3600 => tr_format!(
            "{} 分钟前粘贴",
            "{} 分鐘前貼上",
            "Pasted {} min ago",
            seconds / 60
        ),
        _ => tr_format!(
            "{} 小时前粘贴",
            "{} 小時前貼上",
            "Pasted {} h ago",
            seconds / 3600
        ),
    }
}

/// 任务的种类；还没定下的为「待确定」。
fn kind(row: &Row) -> String {
    match &row.task.spec.kind {
        Kind::Pending(_) => tr!("待确定", "待確定", "Pending"),
        Kind::Hls(_) => format::stream_kind(&row.task.spec.url).label(),
        Kind::FlvLive(_) => "HTTP-FLV",
        Kind::File(_) => tr!("文件", "檔案", "File"),
        Kind::Torrent(_) => "BT",
        Kind::Cloud(_) => tr!("云离线", "雲離線", "Cloud download"),
        Kind::Web(_) => tr!("网页视频", "網頁影片", "Web video"),
    }
    .to_owned()
}

/// 在运行的任务下了多少：HLS 为片数（写出时为写出），BT 另写节点数，云离线在网盘那边下时为网盘报的百分比；还不
/// 知道时为 None。
fn running_amount(row: &Row) -> Option<String> {
    if row.written_share().is_some() {
        return Some(tr!("写出中", "輸出中", "Saving").to_owned());
    }
    if let Some(amount) = Amount::of(row) {
        return match amount.total {
            0 if amount.done == 0 => None,
            0 => Some(tr_format!("{} 片", "{} 片", "Segments · {}", amount.done)),
            total => Some(tr_format!(
                "{} / {total} 片",
                "{} / {total} 片",
                "Segments · {} / {total}",
                amount.done
            )),
        };
    }
    if let Some(CloudProgress::Remote { percent, .. }) = row.cloud_progress.as_ref() {
        return Some(tr_format!(
            "网盘下载中 {percent}%",
            "雲端硬碟下載中 {percent}%",
            "Cloud download {percent}%"
        ));
    }
    let bytes = FileAmount::of(row).map(|amount| bytes_text(&amount));
    match row.torrent_progress.as_ref() {
        Some(progress) if progress.phase == TorrentPhase::Downloading => Some(match bytes {
            Some(bytes) => tr_format!(
                "{} 个节点 · {bytes}",
                "{} 個節點 · {bytes}",
                "Peers · {} · {bytes}",
                progress.peers
            ),
            None => tr_format!("{} 个节点", "{} 個節點", "Peers · {}", progress.peers),
        }),
        _ => bytes,
    }
}

/// 停着的任务已有的：按任务目录里读到的（BT 为续传数据，云离线为存储里记着的）；没有内容或还没读到时为 None。
fn kept_amount(row: &Row) -> Option<String> {
    if let Some(amount) = Amount::of(row) {
        if row.recording() {
            return (amount.done > 0).then(|| {
                tr_format!(
                    "已录 {}",
                    "已錄 {}",
                    "Recorded {}",
                    format::clock(amount.duration)
                )
            });
        }
        return match amount.total {
            _ if amount.done == 0 => None,
            0 => Some(tr_format!("{} 片", "{} 片", "Segments · {}", amount.done)),
            total => Some(tr_format!(
                "{} / {total} 片",
                "{} / {total} 片",
                "Segments · {} / {total}",
                amount.done
            )),
        };
    }
    FileAmount::of(row)
        .filter(|amount| amount.bytes > 0)
        .map(|amount| bytes_text(&amount))
}

/// 停着的任务已有的比例（0 到 1）：直播录制与不知道合计的为 0。
fn kept_share(row: &Row) -> f32 {
    if let Some(amount) = Amount::of(row) {
        return if row.recording() {
            0.
        } else {
            amount.fraction()
        };
    }
    FileAmount::of(row)
        .and_then(|amount| amount.fraction())
        .unwrap_or(0.)
}

fn bytes_text(amount: &FileAmount) -> String {
    match amount.total {
        Some(total) => format!("{} / {}", format::bytes(amount.bytes), format::bytes(total)),
        None => format::bytes(amount.bytes),
    }
}

/// 在运行的任务右边：速度，下面是剩余时间（算得出时）。
fn speed(row: &Row, now: Instant) -> Right {
    let rate = row.rate.bytes_per_second(now);
    let left = if let Some(amount) = Amount::of(row).filter(|amount| amount.total > 0) {
        row.rate
            .remaining(now, amount.total.saturating_sub(amount.done))
    } else {
        FileAmount::of(row)
            .and_then(|amount| amount.total.map(|total| total.saturating_sub(amount.bytes)))
            .filter(|_| rate > 0.)
            .map(|left| Duration::from_secs_f64(left as f64 / rate))
    };
    Right::Text {
        main: format!("{}/s", format::bytes(rate as u64)),
        sub: left.map(|left| tr_format!("剩余 {}", "剩餘 {}", "{} left", format::duration(left))),
        color: theme::ink(),
    }
}

fn join<const N: usize>(parts: [Option<String>; N]) -> String {
    parts.into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

/// 行首的小环；`spin` 为准备中的小弧此刻转到哪（整圈为 1）。
fn mark(mark: Mark, spin: f32) -> impl IntoElement {
    let frame = div().size(px(MARK)).flex_none();
    let track = theme::alpha(theme::ink(), 0.14);
    match mark {
        Mark::Needs => frame
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .border(px(1.5))
            .border_dashed()
            .border_color(theme::alpha(theme::warn(), 0.9))
            .child(widgets::dot(theme::warn(), 6.))
            .into_any_element(),
        Mark::Queued => frame
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .border(px(1.5))
            .border_dashed()
            .border_color(theme::alpha(theme::ink(), 0.36))
            .child(
                div()
                    .size(px(MARK - 10.))
                    .rounded_full()
                    .border(px(1.5))
                    .border_color(theme::alpha(theme::ink(), 0.28)),
            )
            .into_any_element(),
        Mark::Done => frame
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(theme::alpha(theme::accent(), 0.10))
            .border(px(1.6))
            .border_color(theme::alpha(theme::accent(), 0.52))
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme::accent())
            .child("✓")
            .into_any_element(),
        Mark::Live => frame
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .border_2()
            .border_color(theme::live())
            .child(widgets::dot(theme::live(), 8.))
            .into_any_element(),
        Mark::LiveSentinel {
            failed: true,
            probing: false,
        } => frame
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .border(px(1.5))
            .border_dashed()
            .border_color(theme::alpha(theme::warn(), 0.9))
            .child(widgets::dot(theme::warn(), 6.))
            .into_any_element(),
        Mark::LiveSentinel { probing: true, .. } => frame
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, _| {
                        widgets::ring::arc(bounds, MARK_WIDTH, 0., 1., track, window);
                        widgets::ring::arc(
                            bounds,
                            MARK_WIDTH,
                            spin,
                            SEEK_SPAN,
                            theme::live(),
                            window,
                        );
                    },
                )
                .size_full(),
            )
            .into_any_element(),
        Mark::LiveSentinel {
            failed: false,
            probing: false,
        } => frame
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(theme::alpha(theme::live(), 0.10))
            .border(px(1.5))
            .border_color(theme::alpha(theme::live(), 0.55))
            .child(
                div()
                    .size(px(MARK - 11.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .border_1()
                    .border_color(theme::alpha(theme::live(), 0.36))
                    .child(widgets::dot(theme::live(), 6.)),
            )
            .into_any_element(),
        Mark::BatchNeed => frame
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .border(px(1.))
            .border_dashed()
            .border_color(theme::alpha(theme::warn(), 0.75))
            .child(
                div()
                    .size(px(MARK - 9.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .border(px(1.8))
                    .border_dashed()
                    .border_color(theme::alpha(theme::warn(), 0.95))
                    .child(widgets::dot(theme::warn(), 5.)),
            )
            .into_any_element(),
        Mark::Batch(fraction, color) => {
            let outer = theme::alpha(theme::ink(), 0.24);
            frame
                .child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, (), window, _| {
                            widgets::ring::arc(bounds, 1., 0., 1., outer, window);
                            let inset = px(4.2);
                            let inner = Bounds::new(
                                point(bounds.origin.x + inset, bounds.origin.y + inset),
                                size(
                                    bounds.size.width - inset * 2.,
                                    bounds.size.height - inset * 2.,
                                ),
                            );
                            widgets::ring::arc(inner, 2.4, 0., 1., track, window);
                            widgets::ring::arc(inner, 2.4, 0., fraction, color, window);
                        },
                    )
                    .size_full(),
                )
                .into_any_element()
        }
        Mark::Seeking | Mark::Progress(..) | Mark::Full(_) => {
            let (from, span, color) = match mark {
                Mark::Seeking => (spin, SEEK_SPAN, theme::accent()),
                Mark::Progress(fraction, color) => (0., fraction, color),
                Mark::Full(color) => (0., 1., color),
                Mark::Needs
                | Mark::Live
                | Mark::LiveSentinel { .. }
                | Mark::Queued
                | Mark::Done
                | Mark::BatchNeed
                | Mark::Batch(..) => {
                    unreachable!("上面分支已处理")
                }
            };
            frame
                .child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, (), window, _| {
                            widgets::ring::arc(bounds, MARK_WIDTH, 0., 1., track, window);
                            widgets::ring::arc(bounds, MARK_WIDTH, from, span, color, window);
                        },
                    )
                    .size_full(),
                )
                .into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use solen_app::{Failure, FailureKind, Status, TaskId};

    use super::*;
    use crate::tasks::sample;

    fn row(id: i64, status: Status, since: u64) -> Row {
        let mut row = sample::row(status, false, None);
        row.task.id = TaskId(id);
        row.since = since;
        row
    }

    fn failed() -> Status {
        Status::Failed(Failure {
            kind: FailureKind::Network,
            message: "断了".into(),
            detail: None,
        })
    }

    /// 四组按定下的顺序；等你处理的新进的在上，完成的做种在前、再按完成时刻新的在上、没有完成时刻的在后。
    #[test]
    fn rows_are_grouped_and_ordered() {
        let mut done_old = row(5, Status::Done, 0);
        done_old.task.finished_at = Some(100);
        let mut done_new = row(6, Status::Done, 0);
        done_new.task.finished_at = Some(200);
        let done_unknown = row(7, Status::Done, 0);
        let mut seeding = row(8, Status::Done, 0);
        seeding.task.seeding = true;
        let rows = vec![
            row(1, failed(), 3),
            row(2, Status::Running, 0),
            row(3, Status::Waiting(Ask::Quality), 9),
            row(4, Status::Paused, 0),
            done_unknown,
            done_old,
            done_new,
            seeding,
            row(9, Status::Preparing, 0),
        ];
        let task = |id, group| Entry::Task {
            id: TaskId(id),
            group,
            from_batch: None,
        };
        assert_eq!(
            arrange(&rows),
            vec![
                Entry::Group(Group::Waiting, 2),
                task(3, Group::Waiting),
                task(1, Group::Waiting),
                Entry::Group(Group::Active, 2),
                task(2, Group::Active),
                task(9, Group::Active),
                Entry::Group(Group::Paused, 1),
                task(4, Group::Paused),
                Entry::Group(Group::Done, 4),
                task(8, Group::Done),
                task(6, Group::Done),
                task(5, Group::Done),
                task(7, Group::Done),
            ]
        );
    }

    /// 选中的被移除：选同组的下一个，没有时选前一个；组空了选进行中的第一个，再没有时选列表里的第一个。
    #[test]
    fn removing_the_selected_task_selects_a_neighbour() {
        let rows = vec![
            row(1, Status::Paused, 0),
            row(2, Status::Paused, 0),
            row(3, Status::Paused, 0),
            row(4, Status::Running, 0),
            row(5, Status::Done, 0),
        ];
        let old = arrange(&rows);
        let without = |gone: &[i64]| {
            let kept: Vec<Row> = rows
                .iter()
                .filter(|row| !gone.contains(&row.task.id.0))
                .map(|row| self::row(row.task.id.0, row.task.status.clone(), 0))
                .collect();
            arrange(&kept)
        };
        assert_eq!(successor(&old, &without(&[2]), TaskId(2)), Some(TaskId(3)));
        assert_eq!(successor(&old, &without(&[3]), TaskId(3)), Some(TaskId(2)));
        let only_paused = arrange(&rows[..3]);
        let none_left = arrange(&[row(4, Status::Running, 0), row(5, Status::Done, 0)]);
        assert_eq!(
            successor(&only_paused, &none_left, TaskId(1)),
            Some(TaskId(4))
        );
        let done_only = arrange(&[row(5, Status::Done, 0)]);
        assert_eq!(
            successor(&arrange(&rows[3..]), &done_only, TaskId(4)),
            Some(TaskId(5))
        );
        assert_eq!(successor(&done_only, &[], TaskId(5)), None);
    }

    /// 准备中的写这一步，在网页里找流时右边写开着几个网页；等用户的写在等什么与按钮；失败的写说明的第一句与简写。
    #[test]
    fn rows_say_what_the_task_is_doing() {
        let now = Instant::now();
        let mut preparing = row(1, Status::Preparing, 0);
        preparing.preparation = Some(Stage::Working(Step::Page { found: 2 }));
        let seen = look(&preparing, now, 0, (2, 2), None);
        assert_eq!(seen.detail, "正在网页中查找视频流 · 找到 2 条");
        assert!(matches!(seen.right, Right::Text { main, .. } if main == "网页 2 / 2"));
        preparing.preparation = Some(Stage::Working(Step::Identifying));
        let seen = look(&preparing, now, 30, (0, 2), None);
        assert!(matches!(seen.right, Right::Text { main, .. } if main == "刚刚粘贴"));

        let waiting = row(2, Status::Waiting(Ask::Page(PageAsk::Challenge)), 0);
        let seen = look(&waiting, now, 0, (0, 2), None);
        assert_eq!(seen.detail, "a.example · 网站要求人机验证");
        assert_eq!(seen.right, Right::Ask("验证"));

        let stream_waiting = row(5, Status::Waiting(Ask::Stream), 0);
        let seen_stream = look(&stream_waiting, now, 0, (0, 2), None);
        assert_eq!(seen_stream.detail, "a.example · 等待选择媒体");
        assert_eq!(seen_stream.right, Right::Ask("选择媒体"));

        let forbidden = row(
            3,
            Status::Failed(Failure {
                kind: FailureKind::Status(403),
                message: "HTTP 403".into(),
                detail: None,
            }),
            0,
        );
        let seen = look(&forbidden, now, 0, (0, 2), None);
        assert_eq!(seen.detail, "a.example · 服务器拒绝了请求");
        assert!(matches!(seen.right, Right::Text { main, .. } if main == "403"));

        let server_error = row(
            4,
            Status::Failed(Failure {
                kind: FailureKind::Status(500),
                message: "HTTP 500".into(),
                detail: None,
            }),
            0,
        );
        let seen_500 = look(&server_error, now, 0, (0, 2), None);
        assert_eq!(seen_500.detail, "a.example · 服务器没有正常回应");
        assert!(matches!(seen_500.right, Right::Text { main, .. } if main == "500"));
    }

    /// 批次在后台进行时，需要处理的子任务同时浮出到「等你处理」；其余项都完成后只剩失败项时，批次行整体移入「等你处理」且不再重复单独列出子任务。
    #[test]
    fn batches_float_waiting_children_while_active_and_move_to_waiting_when_stopped() {
        use solen_app::web::Preference;
        use solen_app::{BatchPreferences, BatchSource};
        use std::path::PathBuf;

        let prefs = BatchPreferences {
            max_height: None,
            web_preference: Preference::Quality,
            audio_only: false,
            folder: PathBuf::from("/dl"),
            auto_categorize: true,
            naming_template: String::new(),
        };
        let preview = Batch {
            id: BatchId(10),
            title: "预览批次".into(),
            source: BatchSource::Paste,
            phase: BatchPhase::Previewing,
            preferences: prefs.clone(),
            explicit_prefs: solen_app::BatchPreferenceMask::default(),
            proxy: solen_app::TaskProxy::default(),
            original_count: 2,
            created_at: 100,
            started_at: None,
            items: Vec::new(),
        };
        assert_eq!(
            arrange_all(&[], &[preview], &[], KindFilter::All, ""),
            vec![
                Entry::Group(Group::Waiting, 1),
                Entry::Batch(BatchId(10), Group::Waiting),
            ]
        );

        let active_batch = Batch {
            id: BatchId(20),
            title: "进行中批次".into(),
            source: BatchSource::Paste,
            phase: BatchPhase::Active,
            preferences: prefs,
            explicit_prefs: solen_app::BatchPreferenceMask::default(),
            proxy: solen_app::TaskProxy::default(),
            original_count: 3,
            created_at: 200,
            started_at: Some(210),
            items: Vec::new(),
        };
        let mut r_run = row(1, Status::Running, 1);
        r_run.task.batch_id = Some(BatchId(20));
        let mut r_wait = row(2, Status::Waiting(Ask::Quality), 5);
        r_wait.task.batch_id = Some(BatchId(20));
        let mut r_done = row(3, Status::Done, 2);
        r_done.task.batch_id = Some(BatchId(20));

        // 还有项在下载中：批次归入「进行中」，等你处理的子任务单独浮出在「等你处理」
        assert_eq!(
            arrange_all(
                &[r_run, r_wait, r_done],
                std::slice::from_ref(&active_batch),
                &[],
                KindFilter::All,
                "",
            ),
            vec![
                Entry::Group(Group::Waiting, 1),
                Entry::Task {
                    id: TaskId(2),
                    group: Group::Waiting,
                    from_batch: Some(BatchId(20)),
                },
                Entry::Group(Group::Active, 1),
                Entry::Batch(BatchId(20), Group::Active),
            ]
        );

        // 整批暂停且含失败项时：批次行必须留在「已暂停」，失败子项浮出到「等你处理」
        let mut r_paused = row(5, Status::Paused, 3);
        r_paused.task.batch_id = Some(BatchId(20));
        let mut r_fail_while_paused = row(6, failed(), 9);
        r_fail_while_paused.task.batch_id = Some(BatchId(20));
        assert_eq!(
            arrange_all(
                &[r_paused, r_fail_while_paused],
                std::slice::from_ref(&active_batch),
                &[],
                KindFilter::All,
                "",
            ),
            vec![
                Entry::Group(Group::Waiting, 1),
                Entry::Task {
                    id: TaskId(6),
                    group: Group::Waiting,
                    from_batch: Some(BatchId(20)),
                },
                Entry::Group(Group::Paused, 1),
                Entry::Batch(BatchId(20), Group::Paused),
            ]
        );

        // 其余项都已完成，只剩失败项：批次自身移入「等你处理」，子任务不再单独重复列出（稿 B3）
        let mut r_done2 = row(3, Status::Done, 2);
        r_done2.task.batch_id = Some(BatchId(20));
        let mut r_fail = row(4, failed(), 8);
        r_fail.task.batch_id = Some(BatchId(20));
        assert_eq!(
            arrange_all(
                &[r_done2, r_fail],
                &[active_batch],
                &[],
                KindFilter::All,
                ""
            ),
            vec![
                Entry::Group(Group::Waiting, 1),
                Entry::Batch(BatchId(20), Group::Waiting),
            ]
        );
    }

    /// 等待开播的直播预约归入「等待开播」组（位于「等你处理」与「进行中」之间），并响应直播类型筛选与关键词过滤；
    /// 已转入正式录制、已完成或已取消的预约不再重复驻留于「等待开播」组。
    #[test]
    fn live_reservations_form_sentinel_group_and_respect_filters() {
        let make_res = |id: i64, title: &str, status: LiveReservationStatus| LiveReservation {
            id: LiveReservationId(id),
            title: title.to_owned(),
            url: format!("https://live.example/room-{id}/index.m3u8"),
            folder: std::path::PathBuf::from("/dl"),
            start_at: 100,
            end_at: None,
            segment_minutes: None,
            poll_interval_secs: 30,
            max_wait_minutes: 180,
            status,
            active_task_id: None,
            segment_started_at: None,
            recorded_task_ids: Vec::new(),
            last_probe_at: None,
            last_error: None,
            created_at: 100,
            finished_at: None,
            postprocess_preset_id: None,
        };

        let reservations = vec![
            make_res(1, "早间发布会", LiveReservationStatus::Waiting),
            make_res(2, "晚间赛事直播", LiveReservationStatus::Polling),
            make_res(3, "已开播房间", LiveReservationStatus::Recording),
            make_res(4, "已取消房间", LiveReservationStatus::Cancelled),
            make_res(5, "探测超时房间", LiveReservationStatus::Failed),
        ];
        let rows = vec![
            row(10, Status::Waiting(Ask::Quality), 1),
            row(11, Status::Running, 2),
        ];

        assert_eq!(
            arrange_all(&rows, &[], &reservations, KindFilter::All, ""),
            vec![
                Entry::Group(Group::Waiting, 1),
                Entry::Task {
                    id: TaskId(10),
                    group: Group::Waiting,
                    from_batch: None,
                },
                Entry::Group(Group::LiveSentinel, 3),
                Entry::LiveReservation(LiveReservationId(5)),
                Entry::LiveReservation(LiveReservationId(2)),
                Entry::LiveReservation(LiveReservationId(1)),
                Entry::Group(Group::Active, 1),
                Entry::Task {
                    id: TaskId(11),
                    group: Group::Active,
                    from_batch: None,
                },
            ]
        );

        // 切到「文件」类型筛选时隐藏直播预约；切到「直播」筛选且输入搜索词时精准保留匹配项
        assert!(
            !arrange_all(&rows, &[], &reservations, KindFilter::File, "")
                .iter()
                .any(|e| matches!(e, Entry::LiveReservation(_)))
        );
        assert_eq!(
            arrange_all(&[], &[], &reservations, KindFilter::Live, "赛事"),
            vec![
                Entry::Group(Group::LiveSentinel, 1),
                Entry::LiveReservation(LiveReservationId(2)),
            ]
        );
    }
}
