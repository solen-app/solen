//! 文件名只编辑主名。目录、格式或主名变化时重新预览，实际开始时由服务重新检查冲突。

mod destination;

use std::path::Path;
use std::time::Duration;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{App, AppContext as _, Context, Div, Entity, Subscription, Task, Window};
use solen_app::{Handle, Offer, OutputEntries, OutputPreview, Recognized, TaskId};

use super::Shell;
use crate::format;
use crate::stage::{self, Pick, Picks};
use crate::vod_picker::{
    DestinationBarCallbacks, DestinationBarSpec, destination_force_expanded, render_destination_bar,
};

pub(super) struct Draft {
    pub input: Entity<InputState>,
    pub picks: Picks,
    pub name: Option<String>,
    pub expanded: bool,
    initial: Option<String>,
    suffix: String,
    result: Option<Result<OutputPreview, String>>,
    free: Option<Result<u64, String>>,
    _events: Subscription,
    check: Option<Task<()>>,
}

impl Draft {
    /// 切换来源后扩展名可能变化，只保留预览已核对的自定义主名。
    pub fn custom_stem(&self) -> Option<String> {
        self.name.as_ref()?;
        Some(self.result.as_ref()?.as_ref().ok()?.stem.clone())
    }

    pub fn ready(&self) -> bool {
        matches!(&self.result, Some(Ok(_))) && matches!(self.free, Some(Ok(_)))
    }
}

pub(crate) fn destination_space(
    folder: &Path,
    category_subdir: bool,
    entries: OutputEntries,
    required: Option<u64>,
) -> Result<u64, String> {
    let target =
        destination::check(folder, category_subdir, entries).map_err(|error| {
            match error.kind() {
                std::io::ErrorKind::NotFound => {
                    tr!("保存目录不存在", "儲存目錄不存在", "Save folder missing").to_owned()
                }
                std::io::ErrorKind::NotADirectory => tr!(
                    "保存位置不是文件夹，请重新选择",
                    "儲存位置不是資料夾，請重新選擇",
                    "The destination is not a folder. Choose another folder."
                )
                .to_owned(),
                std::io::ErrorKind::PermissionDenied => tr!(
                    "无权在此目录保存，请更换目录或检查权限",
                    "無權在此目錄儲存，請更換目錄或檢查權限",
                    "Permission denied. Choose another folder or check its permissions."
                )
                .to_owned(),
                _ => tr_format!(
                    "无法检查保存目录 · {error}",
                    "無法檢查儲存目錄 · {error}",
                    "Cannot check the save folder · {error}"
                ),
            }
        })?;
    let available = crate::tasks::free_space(target)?;
    if let Some(bytes) = required.filter(|b| *b > available) {
        let free = format::bytes(available);
        let need = format::bytes(bytes);
        return Err(tr_format!(
            "可用 {free}，需要 {need}。请更改目录或释放空间",
            "可用 {free}，需要 {need}。請更改目錄或釋放空間",
            "{free} free, {need} required. Choose a folder or free up space."
        ));
    }
    Ok(available)
}

impl Shell {
    pub(super) fn output_for_selected(&self, cx: &App) -> Option<&Draft> {
        self.outputs.get(&self.selected(cx)?)
    }

    pub(super) fn sync_output(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tasks = self.tasks.read(cx);
        self.outputs.retain(|id, d| {
            tasks
                .row(*id)
                .is_some_and(|row| row.since == d.picks.since && stage::offer(row).is_some())
        });
        let Some(id) = self.selected(cx) else { return };
        let Some(row) = tasks.row(id) else { return };
        let Some(
            offer @ (Offer::Quality(_)
            | Offer::WebQuality(_)
            | Offer::Confirm(_)
            | Offer::Files { .. }),
        ) = stage::offer(row)
        else {
            return;
        };
        let picks = self
            .picks
            .get(&id)
            .filter(|p| p.since == row.since)
            .cloned()
            .unwrap_or_else(|| stage::default_picks(row, offer, Some(tasks.settings())));
        if let Some(draft) = self.outputs.get_mut(&id) {
            let mut prev = draft.picks.clone();
            prev.more_formats = picks.more_formats;
            if prev == picks {
                draft.picks.more_formats = picks.more_formats;
                return;
            }
            draft.picks = picks;
        } else {
            let input = cx.new(|cx| {
                crate::i18n::input(window, cx, || tr!("文件名", "檔案名稱", "File name"))
            });
            let name = self
                .video_picks
                .get(&id)
                .and_then(|saved| saved.name.clone());
            if let Some(name) = &name {
                input.update(cx, |input, cx| input.set_value(name.clone(), window, cx));
            }
            let events = cx.subscribe_in(
                &input,
                window,
                move |this: &mut Self, input, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { .. } => {
                        if this.outputs.get(&id).is_some_and(|d| d.ready()) {
                            this.request_start(id, window, cx);
                        }
                    }
                    InputEvent::Change => {
                        let Some(draft) = this.outputs.get_mut(&id) else {
                            return;
                        };
                        let value = input.read(cx).value().to_string();
                        let name = (draft.initial.as_ref() != Some(&value)).then_some(value);
                        if draft.name != name {
                            draft.name = name;
                            this.check_output(id, false, window, cx);
                        }
                    }
                    InputEvent::Focus | InputEvent::Blur => {}
                },
            );
            self.outputs.insert(
                id,
                Draft {
                    input,
                    picks,
                    name,
                    expanded: false,
                    initial: None,
                    suffix: String::new(),
                    result: None,
                    free: None,
                    _events: events,
                    check: None,
                },
            );
        }
        self.check_output(id, false, window, cx);
    }

    pub(super) fn request_start(
        &mut self,
        id: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(draft) = self.outputs.get(&id).filter(|d| !d.picks.cloud) {
            if draft.ready() {
                self.check_output(id, true, window, cx);
            }
        } else {
            self.start_chosen(id, cx);
        }
    }

    /// 预览和点击开始可能相隔很久，提交时需复查磁盘与保存路径。
    fn check_output(
        &mut self,
        id: TaskId,
        start: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tasks = self.tasks.read(cx);
        let Some(row) = tasks.row(id) else { return };
        let Some(offer) = stage::offer(row) else {
            return;
        };
        let Some(draft) = self.outputs.get_mut(&id) else {
            return;
        };
        draft.check = None;
        draft.result = None;
        draft.free = None;
        if draft.picks.cloud {
            return;
        }
        let answer_res = if start {
            draft.picks.answer_checked(offer)
        } else {
            draft.picks.preview_answer(offer)
        };
        let answer = match answer_res {
            Ok(a) => a,
            Err(reason) => {
                draft.result = Some(Err(reason));
                cx.notify();
                return;
            }
        };
        let required = match offer {
            Offer::Confirm(Recognized::Paired { bytes }) => *bytes,
            Offer::Confirm(Recognized::File(file)) => file.length,
            Offer::Files { info, .. } | Offer::Confirm(Recognized::Torrent(info)) => Some(
                info.files
                    .iter()
                    .zip(&draft.picks.wanted)
                    .filter(|(_, selected)| **selected)
                    .map(|(f, _)| f.size)
                    .sum::<u64>(),
            ),
            Offer::WebQuality(web) => web.choices[draft.picks.tier]
                .size
                .filter(|s| s.exact)
                .map(|s| s.bytes),
            _ => None,
        };
        let folder = draft.picks.folder.clone();
        let category_subdir = draft.picks.folder_source == stage::FolderSource::CategorySubdir;
        let handle = Handle::clone(tasks.service());
        let name = draft.name.clone();
        let since = draft.picks.since;
        let original = draft.initial.is_none();
        draft.check = Some(cx.spawn_in(window, async move |this, cx| {
            if !original && !start {
                cx.background_executor()
                    .timer(Duration::from_millis(130))
                    .await;
            }
            let check = cx.background_executor().spawn(async move {
                let result = handle.preview_output(id, &answer, name.as_deref());
                let space = result.as_ref().ok().map(|preview| {
                    destination_space(&folder, category_subdir, preview.entries, required)
                });
                (result.map_err(|e| crate::i18n::error(&e)), space)
            });
            let mut check = std::pin::pin!(check);
            let checked = crate::wait::within(
                check.as_mut(),
                cx.background_executor().timer(Duration::from_secs(5)),
            )
            .await;
            let _closed = this.update_in(cx, |this, window, cx| {
                let on_duplicate = this.tasks.read(cx).settings().on_duplicate;
                let focus_requested = this.focus_output == Some(id)
                    && this.selected(cx) == Some(id)
                    && this.overlay.is_none()
                    && this.question.is_none()
                    && this.popover.is_none()
                    && !this.paste.read(cx).has_uncommitted_text(cx)
                    && (!super::single_column(window) || this.viewing);
                let Some(draft) = this.outputs.get_mut(&id).filter(|d| d.picks.since == since)
                else {
                    return;
                };
                let Some((result, space)) = checked else {
                    draft.result = Some(Err(tr!(
                        "保存位置检查超时",
                        "儲存位置檢查逾時",
                        "Destination check timed out"
                    )
                    .to_owned()));
                    cx.notify();
                    return;
                };
                let is_expanded = draft.expanded
                    || destination_force_expanded(on_duplicate, Some(&result), space.as_ref());
                if let Ok(p) = &result {
                    draft.suffix = p.suffix.clone();
                    if draft.name.is_none() && draft.initial.as_ref() != Some(&p.stem) {
                        draft.initial = Some(p.stem.clone());
                        draft.input.update(cx, |input, cx| {
                            input.set_value(p.stem.clone(), window, cx);
                            if focus_requested && is_expanded {
                                input.focus(window, cx);
                                input.select_all(window, cx);
                            }
                        });
                    }
                    if focus_requested {
                        if !is_expanded {
                            this.stage_focus.focus(window, cx);
                        }
                        this.focus_output = None;
                    }
                }
                draft.free = space;
                draft.result = Some(result);
                if start && draft.ready() && this.selected(cx) == Some(id) {
                    this.start_chosen(id, cx);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn output_editor(&self, id: TaskId, cx: &Context<Self>) -> Div {
        let d = &self.outputs[&id];
        let last = self
            .recent_folders
            .iter()
            .find(|path| **path != d.picks.folder)
            .cloned();
        let tasks = self.tasks.read(cx);
        let offer = tasks.row(id).and_then(stage::offer);
        let selected = match offer {
            Some(Offer::Quality(probe) | Offer::Confirm(Recognized::Hls(probe)))
                if !d.picks.audio_only =>
            {
                probe
                    .master
                    .as_ref()
                    .and_then(|m| m.variants.get(d.picks.tier))
                    .and_then(|v| v.resolution)
                    .map(|r| r.height.min(r.width))
            }
            Some(Offer::WebQuality(web)) => web.choices[d.picks.tier].short_side(),
            _ => None,
        };
        let over = tasks
            .settings()
            .max_height
            .filter(|limit| selected.is_some_and(|s| s > limit.get()))
            .map(|limit| limit.get());
        let on_duplicate = tasks.settings().on_duplicate;
        let entity = cx.entity();

        render_destination_bar(
            DestinationBarSpec {
                id_prefix: "stage",
                input: &d.input,
                custom_name: d.name.as_deref(),
                initial_stem: d.initial.as_deref(),
                raw_suffix: &d.suffix,
                folder: &d.picks.folder,
                folder_source: d.picks.folder_source,
                recent_folder: last,
                home: self.home.as_deref(),
                on_duplicate,
                over_limit: over,
                result: d.result.as_ref(),
                free: d.free.as_ref(),
                user_expanded: d.expanded,
            },
            DestinationBarCallbacks {
                on_set_expanded: {
                    let entity = entity.clone();
                    Box::new(move |expanded, window, cx| {
                        entity.update(cx, |this, cx| {
                            if let Some(draft) = this.outputs.get_mut(&id) {
                                draft.expanded = expanded;
                                if expanded {
                                    draft.input.update(cx, |input, cx| {
                                        input.focus(window, cx);
                                        input.select_all(window, cx);
                                    });
                                } else {
                                    this.stage_focus.focus(window, cx);
                                }
                                cx.notify();
                            }
                        });
                    })
                },
                on_pick_folder: {
                    let entity = entity.clone();
                    Box::new(move |_, cx| {
                        entity.update(cx, |this, cx| this.pick_folder(id, cx));
                    })
                },
                on_reset_folder: {
                    let entity = entity.clone();
                    Box::new(move |_, cx| {
                        entity.update(cx, |this, cx| this.pick(id, Pick::DefaultFolder, cx));
                    })
                },
                on_use_recent_folder: {
                    let entity = entity.clone();
                    Box::new(move |path, _, cx| {
                        entity.update(cx, |this, cx| this.pick(id, Pick::Folder(path), cx));
                    })
                },
                on_use_suggested_stem: {
                    let entity = entity.clone();
                    Box::new(move |stem, window, cx| {
                        entity.update(cx, |this, cx| {
                            if let Some(draft) = this.outputs.get_mut(&id) {
                                draft.name = Some(stem.clone());
                                draft.input.update(cx, |input, cx| {
                                    input.set_value(stem, window, cx);
                                });
                                this.check_output(id, false, window, cx);
                            }
                        });
                    })
                },
                on_recheck: {
                    let entity = entity.clone();
                    Box::new(move |window, cx| {
                        entity.update(cx, |this, cx| this.check_output(id, false, window, cx));
                    })
                },
            },
        )
    }
}
