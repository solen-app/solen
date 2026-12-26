//! 在独立的内存页面显示当前候选的开头。页面仅包含本地模板与媒体字节，不能访问网络。
use super::Shell;
use crate::stage;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, IntoElement as _, ParentElement as _,
    Styled as _, Window, div,
};
use solen_app::{Offer, TaskId};
use solen_webview::{WebProxy, WebView};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Selection {
    id: TaskId,
    since: u64,
    index: usize,
    audio: Option<usize>,
    sound_only: bool,
    language: solen_app::Language,
}

pub(super) struct Preview {
    selection: Selection,
    pub(super) view: Option<Entity<WebView>>,
    failed: bool,
    _loading: gpui_kit::Task<()>,
}

impl Preview {
    pub(super) fn element(&self, cx: &Context<Shell>) -> AnyElement {
        if let Some(view) = &self.view
            && view.read(cx).trouble().is_none()
            && !self.failed
        {
            return view.clone().into_any_element();
        }
        let message = if self.failed || self.view.is_some() {
            tr!(
                "无法预览，请打开网页核对",
                "無法預覽，請開啟網頁確認",
                "Preview unavailable. Check the source page."
            )
        } else {
            tr!("正在载入预览…", "正在載入預覽…", "Loading preview…")
        };
        div()
            .text_color(crate::theme::ink_2())
            .child(message)
            .into_any_element()
    }
}

impl Shell {
    fn preview_selection(&self, cx: &Context<Self>) -> Option<Selection> {
        if self.key_context(cx) != super::keys::SHELL_AND_TASKS
            || self.more.is_some()
            || self.play_menu.is_some()
            || self.in_tray
        {
            return None;
        }
        let tasks = self.tasks.read(cx);
        let row = self.selected_row(tasks, cx)?;
        let offer = stage::offer(row)?;
        let Offer::Streams(streams) = offer else {
            return None;
        };
        let id = row.task.id;
        let picks = self
            .picks
            .get(&id)
            .filter(|p| p.since == row.since)
            .cloned()
            .unwrap_or_else(|| stage::default_picks(row, offer, Some(tasks.settings())));
        let tracks = streams.get(picks.tier)?.tracks()?;
        Some(Selection {
            id,
            since: row.since,
            index: picks.tier,
            audio: picks.paired_sound,
            sound_only: tracks.video.is_none(),
            language: crate::i18n::current(),
        })
    }

    pub(super) fn sync_preview(
        &mut self,
        staged: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = staged.then(|| self.preview_selection(cx)).flatten() else {
            self.preview = None;
            return;
        };
        if self
            .preview
            .as_ref()
            .is_some_and(|p| p.selection == selection)
        {
            return;
        }
        let service = self.tasks.read(cx).service().clone();
        let load = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(250))
                .await;
            let main = service.preview_track(selection.id, selection.index);
            let sound = selection
                .audio
                .map(|i| service.preview_track(selection.id, i));
            let main = main.await;
            let sound = match sound {
                Some(load) => load.await,
                None => Ok(Ok(String::new())),
            };
            let _closed = this.update_in(cx, |this, window, cx| {
                if this.preview.as_ref().map(|p| p.selection) != Some(selection) {
                    return;
                }
                let view = match (main, sound) {
                    (Ok(Ok(main)), Ok(Ok(sound))) => {
                        this.preview_view(selection, main, sound, window, cx)
                    }
                    _ => None,
                };
                let preview = this.preview.as_mut().expect("仍是这一次选片");
                preview.failed = view.is_none();
                preview.view = view;
                cx.notify();
            });
        });
        self.preview = Some(Preview {
            selection,
            view: None,
            failed: false,
            _loading: load,
        });
    }

    fn preview_view(
        &self,
        selection: Selection,
        main: String,
        sound: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<WebView>> {
        let html = include_str!("preview.html")
            .replace(
                "@role@",
                if selection.sound_only {
                    "audio"
                } else {
                    "video"
                },
            )
            .replace("@play@", tr!("播放预览", "播放預覽", "Play preview"))
            .replace("@pause@", tr!("暂停", "暫停", "Pause"))
            .replace(
                "@error@",
                tr!(
                    "无法预览，请打开网页核对",
                    "無法預覽，請開啟網頁確認",
                    "Preview unavailable. Check the source page."
                ),
            )
            .replace("@sound@", &sound)
            .replace("@main@", &main);
        let folder =
            cfg!(target_os = "windows").then(|| self.tasks.read(cx).data_dir().join("preview"));
        if let Some(path) = &folder {
            std::fs::create_dir_all(path).ok()?;
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        const URL: &str = "solen-preview://localhost/";
        let view = WebView::build(
            folder,
            move |b| {
                b.with_visible(false)
                    .with_focused(false)
                    .with_incognito(true)
                    .with_autoplay(false)
                    .with_navigation_handler(|url| {
                        matches!(url.as_str(), URL | "http://solen-preview.localhost/")
                    })
                    .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
                    .with_download_started_handler(|_, _| false)
                    .with_custom_protocol("solen-preview".into(), move |_, _| {
                        wry::http::Response::builder()
                            .header("Content-Type", "text/html; charset=utf-8")
                            .header("Cache-Control", "no-store")
                            .body(html.clone().into_bytes().into())
                            .expect("固定的预览响应头")
                    })
            },
            URL,
            &WebProxy::System,
            move |event| {
                if matches!(
                    event,
                    solen_webview::Event::LoadFailed(_) | solen_webview::Event::ProcessGone
                ) {
                    let _already_failed_or_closed = tx.try_send(());
                }
            },
            window,
            cx,
        )
        .ok()?;
        cx.spawn(async move |this, cx| {
            if rx.recv().await.is_some() {
                let _closed = this.update(cx, |this, cx| {
                    if let Some(p) = &mut this.preview
                        && p.selection == selection
                    {
                        p.view = None;
                        p.failed = true;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
        Some(cx.new(|_| view))
    }
}
