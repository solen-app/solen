//! 停下等用户的任务在舞台上的选择：按任务记着（[`Shell::picks`]），点一下改一处；「开始」时交给服务；改请求头的面板
//! 保存后任务从头准备。

use gpui_kit::{Context, PathPromptOptions, Window};
use solen_app::{Answer, Offer, Status, TaskId};

use super::Shell;
use super::operations::resumes_after_headers;
use crate::stage::{self, Pick, Picks};

#[derive(Default)]
pub(super) struct VideoPicks {
    stream: Option<usize>,
    sound: Option<Option<usize>>,
    output: Option<(Offer, Picks)>,
    pub(super) name: Option<String>,
}

impl Shell {
    pub(super) fn remember_video(&mut self, id: TaskId, cx: &Context<Self>) {
        let tasks = self.tasks.read(cx);
        let Some(row) = tasks.row(id) else { return };
        let Some(offer) = stage::offer(row) else {
            return;
        };
        let picks = self
            .picks
            .get(&id)
            .filter(|p| p.since == row.since)
            .cloned()
            .unwrap_or_else(|| stage::default_picks(row, offer, Some(tasks.settings())));
        let saved = self.video_picks.entry(id).or_default();
        match offer {
            Offer::Streams(_) => {
                saved.stream = Some(picks.tier);
                saved.sound = Some(picks.audio);
            }
            Offer::WebQuality(_) | Offer::Confirm(_) | Offer::Quality(_) => {
                saved.stream.get_or_insert(0);
                saved.name = self.outputs.get(&id).and_then(|d| d.custom_stem());
                saved.output = Some((offer.clone(), picks));
            }
            _ => {}
        }
    }

    /// 任务 `id` 此刻的选择与可选项都在时，对选择做 `change`；改了即记下。
    fn with_picks(
        &mut self,
        id: TaskId,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Picks, &solen_app::Offer),
    ) {
        let tasks = self.tasks.read(cx);
        let Some(row) = tasks.row(id) else {
            return;
        };
        let Some(offer) = stage::offer(row) else {
            return;
        };
        let mut picks = self
            .picks
            .get(&id)
            .filter(|picks| picks.since == row.since)
            .cloned()
            .unwrap_or_else(|| stage::default_picks(row, offer, Some(tasks.settings())));
        change(&mut picks, offer);
        stage::refresh_folder(row, offer, Some(tasks.settings()), &mut picks);
        self.picks.insert(id, picks);
        cx.notify();
    }

    /// 舞台上点了一下。
    pub(super) fn pick(&mut self, id: TaskId, pick: Pick, cx: &mut Context<Self>) {
        self.with_picks(id, cx, |picks, offer| picks.apply(pick, offer));
    }

    /// 为任务 `id` 另选保存目录（只对这个任务）。
    pub(super) fn pick_folder(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("选择", "選擇", "Choose").into()),
        });
        cx.spawn(async move |this, cx| {
            let result = picked.await;
            // 选择期间窗口关掉时不再需要结果
            let _closed = this.update(cx, |this, cx| match result {
                Ok(Ok(Some(mut paths))) if !paths.is_empty() => {
                    this.pick(id, Pick::Folder(paths.swap_remove(0)), cx);
                }
                Ok(Ok(_)) => {}
                Ok(Err(error)) => this.tell(
                    tr_format!(
                        "无法打开目录选择：{error}",
                        "無法開啟目錄選擇：{error}",
                        "Could not open the folder picker. {error}"
                    ),
                    cx,
                ),
                Err(_) => this.tell(
                    tr!(
                        "目录选择没有返回结果",
                        "目錄選擇沒有回傳結果",
                        "The folder picker did not respond"
                    )
                    .to_owned(),
                    cx,
                ),
            });
        })
        .detach();
    }

    /// 照舞台上的选择开始：交给 PikPak 云离线的经 `offload`，其余交上回答。还不能开始时（一个文件也没选）提示原因。
    pub(super) fn start_chosen(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let answer = {
            let tasks = self.tasks.read(cx);
            let Some(row) = tasks.row(id) else {
                return;
            };
            let Some(offer) = stage::offer(row) else {
                return;
            };
            let picks = self
                .picks
                .get(&id)
                .filter(|picks| picks.since == row.since)
                .cloned()
                .unwrap_or_else(|| stage::default_picks(row, offer, Some(tasks.settings())));
            if picks.cloud {
                None
            } else {
                Some(picks.answer(offer))
            }
        };
        match answer {
            None => self.tasks.update(cx, |tasks, cx| tasks.offload(id, cx)),
            Some(Ok(mut answer)) => {
                if let Answer::Tracks { index, audio, .. } = answer {
                    self.remember_video(id, cx);
                    if let Some(saved) = self.video_picks.get(&id)
                        && let Some((_, picks)) = &saved.output
                    {
                        let folder = (picks.folder_source == stage::FolderSource::Manual)
                            .then(|| picks.folder.clone());
                        if folder.is_some() || saved.name.is_some() {
                            answer = Answer::Tracks {
                                audio,
                                index,
                                folder,
                                name: saved.name.clone(),
                            };
                        }
                    }
                }
                let draft = self.outputs.get(&id);
                if draft.is_some_and(|d| !d.ready()) {
                    return;
                }
                let name = draft.and_then(|d| d.name.clone());
                if self
                    .tasks
                    .update(cx, |tasks, cx| tasks.choose_output(id, answer, name, cx))
                    && let Some(picks) = self
                        .picks
                        .get(&id)
                        .filter(|p| p.folder_source == stage::FolderSource::Manual)
                {
                    self.recent_folders.retain(|path| path != &picks.folder);
                    self.recent_folders.insert(0, picks.folder.clone());
                    self.recent_folders.truncate(3);
                }
            }
            Some(Err(reason)) => self.tell(reason.to_owned(), cx),
        }
    }

    /// 存下请求头面板里的请求头：等用户的任务换上它们从头准备，停着的任务存下，改了可能就成的接着跑。面板里还没按回车的
    /// 一条加不进去时什么也不做（原因显示在面板里）。
    pub(super) fn save_stage_headers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, _)) = &self.editing_headers else {
            return;
        };
        let id = *id;
        let Some(row) = self.tasks.read(cx).row(id) else {
            return;
        };
        if !matches!(row.task.status, Status::Waiting(_)) {
            let resume = resumes_after_headers(row);
            self.save_headers(resume, window, cx);
            return;
        }
        let Some((_, editor)) = self.editing_headers.clone() else {
            return;
        };
        let Some(headers) = editor.update(cx, |editor, cx| editor.confirm(window, cx)) else {
            return;
        };
        if self.tasks.update(cx, |tasks, cx| {
            tasks.choose(id, Answer::Headers(headers), cx)
        }) {
            self.video_picks.remove(&id);
            self.editing_headers = None;
            self.sync_clipboard_baseline_if_enabled(cx);
        }
        cx.notify();
    }

    /// 提交重名询问中的自定义文件名。
    pub(super) fn submit_duplicate_rename(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let name = self
            .duplicate_input
            .as_ref()
            .filter(|(tid, _, _)| *tid == id)
            .map(|(_, _, input)| input.read(cx).value().trim().to_owned())
            .unwrap_or_default();
        if name.is_empty() {
            self.tell(
                tr!(
                    "请输入新文件名",
                    "請輸入新檔案名稱",
                    "Enter a new file name"
                )
                .to_owned(),
                cx,
            );
            return;
        }
        self.tasks.update(cx, |tasks, cx| {
            let _chosen = tasks.choose(
                id,
                Answer::Duplicate(solen_app::DuplicateChoice::Rename(name)),
                cx,
            );
        });
    }

    /// 去掉已不适用的选择：任务没了、不在等用户、或可选项换了（[`Picks::since`]）。
    pub(super) fn drop_stale_picks(&mut self, cx: &mut Context<Self>) {
        let tasks = self.tasks.read(cx);
        self.video_picks.retain(|id, saved| {
            let Some(row) = tasks.row(*id) else {
                return false;
            };
            if row.task.spec.pending().is_none() {
                return false;
            }
            if self.picks.get(id).is_some_and(|p| p.since == row.since) {
                return true;
            }
            let Some(offer) = stage::offer(row) else {
                return true;
            };
            let mut picks = stage::default_picks(row, offer, Some(tasks.settings()));
            match offer {
                Offer::Streams(options) => {
                    if let Some(index) = saved
                        .stream
                        .filter(|i| options.get(*i).is_some_and(|v| v.probed.is_ok()))
                    {
                        picks.apply(Pick::Tier(index), offer);
                        if let Some(sound) = saved.sound {
                            picks.apply(Pick::Sound(sound), offer);
                        }
                    }
                }
                Offer::WebQuality(_) | Offer::Confirm(_) | Offer::Quality(_) => {
                    if let Some((old, selected)) = &saved.output {
                        if old == offer {
                            picks = selected.clone();
                            picks.since = row.since;
                        } else if selected.folder_source == stage::FolderSource::Manual {
                            picks.apply(Pick::Folder(selected.folder.clone()), offer);
                        }
                    }
                }
                _ => return true,
            }
            self.picks.insert(*id, picks);
            true
        });
        self.picks.retain(|id, picks| {
            tasks.row(*id).is_some_and(|row| {
                matches!(row.task.status, Status::Waiting(_)) && row.since == picks.since
            })
        });
        self.checksum_logged
            .retain(|id, _| tasks.row(*id).is_some());
    }
}
