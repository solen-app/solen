//! 窗口里对一个任务的操作：交给 [`crate::tasks::Tasks`] 做，这里管窗口自己的那部分（放弃要再点一次确认、
//! 请求头编辑框的开关）。

use gpui_kit::{AppContext as _, Context, SharedString, Window};
use solen_app::{ReplaceInput, ReplaceOutcome, Situation, TaskId, curl, plan};

use super::Shell;
use crate::headers::HeadersEditor;
use crate::tasks::Row;

/// 停着的任务 `row` 改了请求头之后要不要接着跑。
pub(super) fn resumes_after_headers(row: &Row) -> bool {
    plan(
        &row.task,
        Situation {
            recording: row.recording(),
            offered: false,
            logging_in: row.logging_in(),
            pages: true,
            plugin_installable: false,
            site_cookie_extension: false,
            done_target: solen_app::DoneTarget::Auto,
        },
    )
    .resume_after_headers
}

impl Shell {
    /// 继续：开始了就关掉请求头编辑框（没开始时编辑框里填的留着）。
    pub(super) fn resume(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if self.tasks.update(cx, |tasks, cx| tasks.resume(id, cx)) {
            self.editing_headers = None;
        }
    }

    /// 安装或重装网页视频任务所需的插件并继续：开始了就关掉请求头编辑框。
    pub(super) fn install_task_plugin(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if self
            .tasks
            .update(cx, |tasks, cx| tasks.install_task_plugin(id, cx))
        {
            self.editing_headers = None;
        }
    }

    /// 不再续录，只写出已录的：开始了就关掉请求头编辑框。
    pub(super) fn write_recorded(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if self
            .tasks
            .update(cx, |tasks, cx| tasks.write_recorded(id, cx))
        {
            self.editing_headers = None;
        }
    }

    /// 改存本地 HLS 再跑：开始了就关掉请求头编辑框。
    pub(super) fn switch_to_hls(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if self
            .tasks
            .update(cx, |tasks, cx| tasks.switch_to_hls(id, cx))
        {
            self.editing_headers = None;
        }
    }

    pub(super) fn switch_to_matroska(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if self
            .tasks
            .update(cx, |tasks, cx| tasks.switch_to_matroska(id, cx))
        {
            self.editing_headers = None;
        }
    }

    /// 放弃任务：要删已下载内容的，第一次点只是要求确认。
    pub(super) fn discard(&mut self, id: TaskId, confirmed: bool, cx: &mut Context<Self>) {
        if !confirmed {
            self.confirm_discard = Some(id);
            cx.notify();
            return;
        }
        self.confirm_discard = None;
        self.tasks.read(cx).discard(id);
    }

    /// 连同本地受管文件一起删除已完成任务：第一次点要求确认，第二次点执行删除。
    pub(super) fn delete_files(&mut self, id: TaskId, confirmed: bool, cx: &mut Context<Self>) {
        if !confirmed {
            self.confirm_discard = Some(id);
            cx.notify();
            return;
        }
        self.confirm_discard = None;
        self.tasks
            .update(cx, |tasks, cx| tasks.delete_files(id, cx));
    }

    /// 登录云离线插件：若任务已绑定云离线插件则打开舞台插件登录，否则打开插件页安装或选择云离线插件。
    pub(super) fn log_in_cloud_plugin(
        &mut self,
        id: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bound_plugin = self
            .tasks
            .read(cx)
            .row(id)
            .and_then(|row| row.task.spec.cloud())
            .and_then(|cloud| cloud.plugin.clone());
        if let Some(plugin_id) = bound_plugin {
            self.open_stage_plugin_login(plugin_id, window, cx);
        } else {
            self.open_plugins(None, window, cx);
        }
    }

    /// 打开停着的任务 `id` 的请求头编辑框，填上它现在的请求头。
    pub(super) fn edit_headers(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(spec) = self.tasks.read(cx).row(id).map(|row| row.task.spec.clone()) else {
            return;
        };
        let editor = cx.new(|cx| HeadersEditor::new(spec.url, spec.headers, window, cx));
        editor.update(cx, |editor, cx| editor.focus(window, cx));
        self.editing_headers = Some((id, editor));
        cx.notify();
    }

    /// 粘贴剪贴板里的 curl 命令换掉停着的任务 `id` 的请求头并重试。剪贴板里不是 curl 命令、命令用不了时打开编辑框，写明
    /// 原因。
    pub(super) fn paste_curl(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_headers(id, window, cx);
        let Some((_, editor)) = self.editing_headers.clone() else {
            return;
        };
        let text = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default();
        crate::clipboard::mark_consumed(&text);
        if editor.update(cx, |editor, cx| editor.paste_command(&text, cx)) {
            self.save_headers(true, window, cx);
        }
    }

    /// 存下编辑框里的请求头，`resume` 时接着续传续录；编辑框里还没按回车的一条加不进去时什么也不做（原因显示在编辑
    /// 框里），存不进时编辑框留着（原因在提示里）。
    pub(super) fn save_headers(
        &mut self,
        resume: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((id, editor)) = self.editing_headers.clone() else {
            return;
        };
        let Some(headers) = editor.update(cx, |editor, cx| editor.confirm(window, cx)) else {
            return;
        };
        let saved = self
            .tasks
            .update(cx, |tasks, cx| tasks.set_headers(id, headers, resume, cx));
        if saved {
            self.editing_headers = None;
            self.sync_clipboard_baseline_if_enabled(cx);
        }
        cx.notify();
    }

    /// 读取任务 `id` 换源输入框当前的完整待提交文本（若框内显示的是脱敏后的 cURL 地址，则还原为整条命令）。
    pub(super) fn replace_submission(&self, id: TaskId, cx: &gpui_kit::App) -> String {
        let Some((_, input)) = self.replace_input.as_ref().filter(|(tid, _)| *tid == id) else {
            return String::new();
        };
        let value = input.read(cx).value();
        match &self.replace_command {
            Some((tid, shown, command)) if *tid == id && *shown == value => command.clone(),
            _ => value.to_string(),
        }
    }

    /// 换源输入框整段粘贴：curl 命令在框内只脱敏显示 URL，同时立即触发后台身份核对。
    pub(super) fn paste_into_replace_input(
        &mut self,
        id: TaskId,
        raw: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::clipboard::mark_consumed(&raw);
        if let Some((_, input)) = self
            .replace_input
            .as_ref()
            .filter(|(tid, _)| *tid == id)
            .cloned()
        {
            let shown_curl = curl::is_command(&raw)
                .then(|| curl::parse(&raw).ok())
                .flatten()
                .map(|req| SharedString::from(req.url.to_string()));
            match shown_curl {
                Some(shown) => {
                    let display = shown.to_string();
                    input.update(cx, |state, cx| state.set_value(display, window, cx));
                    self.replace_command = Some((id, shown, raw.clone()));
                }
                None => {
                    let trimmed = raw.trim().to_owned();
                    input.update(cx, |state, cx| state.set_value(trimmed, window, cx));
                    self.replace_command = None;
                }
            }
        }
        self.replace_source_with(id, ReplaceInput::Pasted(raw), true, window, cx);
    }

    /// 提交换源输入框中的新链接或 cURL 命令进行核对。
    pub(super) fn submit_replace_input(
        &mut self,
        id: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = self.replace_submission(id, cx);
        if text.trim().is_empty() {
            return;
        }
        self.replace_source_with(id, ReplaceInput::Pasted(text), true, window, cx);
    }

    /// 发起一次换源核对，结果回写到舞台换源区。
    pub(super) fn replace_source_with(
        &mut self,
        id: TaskId,
        input: ReplaceInput,
        clear_on_settled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace_error = None;
        let strict_full = self.replace_strict_full;
        let rx = match self.tasks.update(cx, |tasks, cx| {
            tasks.replace_source(id, input, strict_full, cx)
        }) {
            Ok(rx) => rx,
            Err(reason) => {
                self.replace_error = Some((id, reason));
                cx.notify();
                return;
            }
        };
        cx.spawn_in(window, async move |this, cx| {
            let Ok(outcome) = rx.await else {
                return;
            };
            let _closed = this.update_in(cx, |this, window, cx| {
                match outcome {
                    Ok(ReplaceOutcome::Resumed(_)) => {
                        this.replace_error = None;
                        this.replace_strict_full = false;
                        this.clear_replace_input(id, false, window, cx);
                    }
                    Ok(ReplaceOutcome::Unconfirmed(_)) => {
                        this.replace_error = None;
                        if clear_on_settled {
                            this.clear_replace_input(id, false, window, cx);
                        }
                    }
                    Ok(ReplaceOutcome::OpeningPage) => {
                        this.replace_error = None;
                    }
                    Err(reason) => {
                        this.replace_error = Some((id, reason));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 重新下载单个已完成、失败或已暂停任务，新建任务后自动切换焦点至新任务。
    pub(super) fn redownload_task(
        &mut self,
        id: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx = match self.tasks.update(cx, |tasks, cx| tasks.redownload(id, cx)) {
            Ok(rx) => rx,
            Err(reason) => {
                self.tell(reason, cx);
                cx.notify();
                return;
            }
        };
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _closed = this.update_in(cx, |this, _, cx| {
                match result {
                    Ok(new_id) => {
                        this.return_to_batch = None;
                        this.select(new_id, super::By::Paste, cx);
                    }
                    Err(reason) => {
                        this.tell(reason, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 针对裁切越界、直播误设裁切或播放列表计划变更的任务：重新探测并强制停在选轨预览舞台供用户修改参数。
    pub(super) fn reconfigure_clip_task(
        &mut self,
        id: TaskId,
        adjust_clip: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prefill = if adjust_clip {
            let tasks_ref = self.tasks.read(cx);
            tasks_ref.row(id).and_then(|row| {
                let clip = row.task.spec.hls().and_then(|h| h.clip)?;
                let duration_ms = match &row.task.status {
                    solen_app::Status::Failed(f) => match f.detail.as_deref() {
                        Some(solen_app::FailureDetail::ClipBeyondEnd { duration_ms }) => {
                            Some(*duration_ms)
                        }
                        _ => None,
                    },
                    _ => None,
                };
                let suggested_start = match duration_ms {
                    Some(dur) if dur > 0 && clip.start_ms() >= dur => dur.saturating_sub(5_000),
                    _ => clip.start_ms(),
                };
                let suggested_end = match (clip.end_ms(), duration_ms) {
                    (Some(e), Some(dur)) if dur > 0 && e > dur => Some(dur),
                    (Some(e), _) if e > suggested_start => Some(e),
                    _ => duration_ms.filter(|d| *d > suggested_start),
                };
                Some((
                    crate::format::clock_ms(suggested_start),
                    suggested_end
                        .map(crate::format::clock_ms)
                        .unwrap_or_default(),
                ))
            })
        } else {
            None
        };
        let rx = match self
            .tasks
            .update(cx, |tasks, cx| tasks.reconfigure_redownload(id, cx))
        {
            Ok(rx) => rx,
            Err(reason) => {
                self.tell(reason, cx);
                cx.notify();
                return;
            }
        };
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _closed = this.update_in(cx, |this, _, cx| {
                match result {
                    Ok(new_id) => {
                        if let Some(times) = prefill {
                            this.pending_clip_prefill.insert(new_id, times);
                        }
                        this.return_to_batch = None;
                        this.select(new_id, super::By::Paste, cx);
                    }
                    Err(reason) => {
                        this.tell(reason, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 换源核对不符时点击「重新下载 · 另存」：保留原任务全部已下数据，新建自动编号任务并选中新任务。
    pub(super) fn redownload_unconfirmed(
        &mut self,
        id: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace_error = None;
        let rx = match self
            .tasks
            .update(cx, |tasks, cx| tasks.download_copy(id, cx))
        {
            Ok(rx) => rx,
            Err(reason) => {
                self.replace_error = Some((id, reason));
                cx.notify();
                return;
            }
        };
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _closed = this.update_in(cx, |this, window, cx| {
                if let Ok(new_id) = result {
                    this.clear_replace_input(id, false, window, cx);
                    this.return_to_batch = None;
                    this.select(new_id, super::By::Paste, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 换源核对不符时点击「换一个地址」：清除未确认警告面板并聚焦换源输入框。
    pub(super) fn try_another_replace_link(
        &mut self,
        id: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace_error = None;
        self.tasks
            .update(cx, |tasks, cx| tasks.dismiss_unconfirmed(id, cx));
        self.clear_replace_input(id, true, window, cx);
        cx.notify();
    }

    fn clear_replace_input(
        &mut self,
        id: TaskId,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace_command = None;
        if let Some((_, input)) = self
            .replace_input
            .as_ref()
            .filter(|(tid, _)| *tid == id)
            .cloned()
        {
            input.update(cx, |state, cx| {
                state.set_value(String::new(), window, cx);
                if focus {
                    state.focus(window, cx);
                }
            });
        }
    }
}
