//! 文件名只编辑主名。目录、格式或主名变化时重新预览，实际开始时由服务重新检查冲突。

mod destination;

use std::path::Path;
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Div, Entity, ParentElement as _, Styled as _, Subscription,
    Task, Window, div, px,
};
use solen_app::{Handle, Offer, OutputEntries, OutputPreview, Recognized, TaskId};

use super::Shell;
use crate::stage::{self, Pick, Picks};
use crate::widgets::{self, Button, Kind, Size};
use crate::{format, theme};

pub(super) struct Draft {
    pub input: Entity<InputState>,
    pub picks: Picks,
    pub name: Option<String>,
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

fn destination_space(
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
        let answer = match draft.picks.answer(offer) {
            Ok(a) => a,
            Err(reason) => {
                draft.result = Some(Err(reason.to_owned()));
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
                let focus = this.focus_output == Some(id)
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
                if let Ok(p) = &result {
                    draft.suffix = p.suffix.clone();
                    if draft.name.is_none() && draft.initial.as_ref() != Some(&p.stem) {
                        draft.initial = Some(p.stem.clone());
                        draft.input.update(cx, |input, cx| {
                            input.set_value(p.stem.clone(), window, cx);
                            if focus {
                                input.focus(window, cx);
                                input.select_all(window, cx);
                            }
                        });
                    }
                    if focus {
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
        let suffix = if d.name.as_ref().is_some_and(|s| {
            s.to_ascii_lowercase()
                .ends_with(&d.suffix.to_ascii_lowercase())
        }) {
            String::new()
        } else {
            d.suffix.clone()
        };
        let label = |s: &'static str| widgets::caption(s).w(px(84.)).flex_none();
        let row = || div().flex().items_center().gap(px(8.));
        let folder = format::path(&d.picks.folder, self.home.as_deref());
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
            .filter(|limit| selected.is_some_and(|s| s > limit.get()));
        let on_duplicate = tasks.settings().on_duplicate;
        let suggested_stem = d.result.as_ref().and_then(|res| {
            let preview = res.as_ref().ok()?;
            if !preview.conflict {
                return None;
            }
            let file_name = preview.path.file_name()?.to_str()?;
            let stem = if !preview.suffix.is_empty()
                && file_name
                    .to_ascii_lowercase()
                    .ends_with(&preview.suffix.to_ascii_lowercase())
            {
                &file_name[..file_name.len() - preview.suffix.len()]
            } else {
                file_name
            };
            (!stem.is_empty() && stem.len() <= 200).then(|| stem.to_owned())
        });
        let info: Div = match &d.result {
            None => div().child(widgets::note(
                tr!(
                    "正在检查保存位置…",
                    "正在檢查儲存位置…",
                    "Checking destination…"
                ),
                false,
            )),
            Some(Err(reason)) => div().child(widgets::note(reason.clone(), true)),
            Some(Ok(preview)) => {
                let mut target =
                    format::path_keep_filename(&preview.path, self.home.as_deref(), 28);
                if let Some(other) = &preview.secondary {
                    target.push_str(" · ");
                    target.push_str(&format::path_keep_filename(other, self.home.as_deref(), 28));
                }
                if preview.conflict {
                    match on_duplicate {
                        solen_app::DuplicatePolicy::AutoNumber => {
                            div().min_w_0().child(widgets::note(
                                tr_format!(
                                    "已有同名文件，开始后将自动保存为 {target}",
                                    "已有同名檔案，開始後將自動儲存為 {target}",
                                    "File exists. Will save as {target}"
                                ),
                                false,
                            ))
                        }
                        solen_app::DuplicatePolicy::Ask => {
                            let msg = tr_format!(
                                "名称已占用。可在此改名，或继续后选择覆盖、改名或另存为 {target}",
                                "名稱已被使用。可在此改名，或繼續後選擇覆寫、改名或另存為 {target}",
                                "Name in use. Rename here, or continue to overwrite, rename, or save as {target}"
                            );
                            div()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .items_start()
                                .gap(px(6.))
                                .child(widgets::note(msg, true).w_full())
                                .when_some(suggested_stem, |line, stem| {
                                    line.child(
                                        Button::new(
                                            "use-suggested-name",
                                            tr!("改用建议名", "改用建議名", "Use suggested name"),
                                            Kind::Secondary,
                                        )
                                        .size(Size::Small)
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                if let Some(draft) = this.outputs.get_mut(&id) {
                                                    let value = stem.clone();
                                                    draft.name = Some(value.clone());
                                                    draft.input.update(cx, |input, cx| {
                                                        input.set_value(value, window, cx);
                                                    });
                                                    this.check_output(id, false, window, cx);
                                                }
                                            }),
                                        ),
                                    )
                                })
                        }
                    }
                } else {
                    div().child(widgets::note(target, false))
                }
            }
        };
        div()
            .flex()
            .flex_col()
            .gap(px(9.))
            .child(
                row()
                    .child(label(tr!("文件名", "檔案名稱", "File name")))
                    .child(
                        widgets::input_frame()
                            .flex_1()
                            .min_w_0()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&d.input).appearance(false)),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(13.))
                                    .text_color(theme::ink_2())
                                    .child(suffix),
                            ),
                    ),
            )
            .child(
                row()
                    .child(label(tr!("保存到", "儲存到", "Save to")))
                    .child(widgets::field(folder).flex_1().min_w_0())
                    .child(
                        Button::new(
                            "folder",
                            tr!("更改 · 仅本次", "更改 · 僅本次", "Choose once"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| this.pick_folder(id, cx))),
                    )
                    .when(d.picks.folder_source == stage::FolderSource::Manual, |line| {
                        line.child(
                            Button::new("folder-reset", tr!("默认", "預設", "Default"), Kind::Text)
                                .size(Size::Small)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.pick(id, Pick::DefaultFolder, cx)
                                })),
                        )
                    }),
            )
            .when_some(last, |col, path| {
                let short = format::path(&path, self.home.as_deref());
                col.child(
                    row()
                        .child(label(tr!("最近使用", "最近使用", "Recent")))
                        .child(
                            Button::new("recent-folder", short, Kind::Text)
                                .max_w(px(320.))
                                .size(Size::Small)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.pick(id, Pick::Folder(path.clone()), cx)
                                })),
                        ),
                )
            })
            .when_some(over, |col, limit| {
                let warning = tr_format!(
                    "所选画质超过偏好上限 {limit}p，开始后将按所选画质下载",
                    "所選畫質超過偏好上限 {limit}p，開始後將依所選畫質下載",
                    "Selected quality exceeds your {limit}p preference. Starting uses the selected quality."
                );
                col.child(widgets::note(warning, true))
            })
            .child(div().pl(px(92.)).min_w_0().child(info))
            .when_some(d.free.as_ref(), |col, free| {
                let note = match free {
                    Ok(n) => {
                        let size = format::bytes(*n);
                        widgets::note(
                            tr_format!(
                                "目标盘可用 {size}",
                                "目標磁碟可用 {size}",
                                "{size} available on target drive"
                            ),
                            false,
                        )
                    }
                    Err(e) => widgets::note(e.clone(), true),
                };
                col.child(div().pl(px(92.)).child(note))
            })
            .when(
                matches!(d.result, Some(Err(_))) || matches!(d.free, Some(Err(_))),
                |col| {
                    col.child(
                        div().pl(px(92.)).child(
                            Button::new(
                                "retry-preview",
                                tr!("重新检查", "重新檢查", "Check again"),
                                Kind::Text,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.check_output(id, false, window, cx)
                            })),
                        ),
                    )
                },
            )
    }
}
