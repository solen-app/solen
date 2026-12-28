//! 「下载」一组：新建任务默认保存到哪、请求经哪个代理。

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    Context, Div, InteractiveElement as _, ParentElement as _, PathPromptOptions, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, px,
};
use hs_m3u8_core::{Proxy, Url};

use super::{Mode, SettingsView, mode_of, row};
use crate::route::Route;
use crate::theme;
use crate::widgets::{self, Button, Kind, Stat, Toward};

impl SettingsView {
    /// 选了一种方式：跟随系统、直连即存，存进了才选中；指定代理要填了端口、核对过再存。
    fn pick(&mut self, mode: Mode, cx: &mut Context<Self>) {
        self.proxy_error = None;
        if mode != Mode::Custom {
            // 在做的核对回来时不再存
            self.address.update(cx, |editor, cx| editor.cancel(cx));
        }
        match mode {
            Mode::System => self.save(Proxy::System, cx),
            Mode::Direct => self.save(Proxy::Direct, cx),
            Mode::Custom => self.mode = Mode::Custom,
        }
        cx.notify();
    }

    /// 存核对过的代理地址 `url`。
    pub(super) fn save_custom(&mut self, url: Url, cx: &mut Context<Self>) {
        self.save(Proxy::Url(url), cx);
        cx.notify();
    }

    /// 存 `proxy`：存进了才换成它，没存进时选中的方式回到存着的。
    fn save(&mut self, proxy: Proxy, cx: &mut Context<Self>) {
        match self.tasks.read(cx).service().set_proxy(&proxy) {
            Ok(()) => {
                self.mode = mode_of(&proxy);
                self.proxy = proxy;
            }
            Err(error) => {
                self.mode = mode_of(&self.proxy);
                self.proxy_error = Some(crate::i18n::error(&error));
            }
        }
    }

    fn change_folder(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("选择", "選擇", "Choose").into()),
        });
        cx.spawn(async move |this, cx| {
            let result = picked.await;
            // 选择期间视图被关掉时不再需要结果
            let _closed = this.update(cx, |this, cx| {
                match result {
                    Ok(Ok(Some(mut paths))) if !paths.is_empty() => {
                        let folder = paths.swap_remove(0);
                        this.folder_error = this
                            .tasks
                            .update(cx, |tasks, cx| tasks.set_folder(folder, cx))
                            .err();
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        this.folder_error = Some(tr_format!(
                            "无法打开目录选择：{error}",
                            "無法開啟目錄選擇：{error}",
                            "Could not open the folder picker. {error}"
                        ))
                    }
                    Err(_) => {
                        this.folder_error = Some(
                            tr!(
                                "目录选择没有返回结果",
                                "目錄選擇沒有回傳結果",
                                "The folder picker did not respond"
                            )
                            .to_owned(),
                        )
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_proxy(&self, cx: &mut Context<Self>) -> Div {
        // 选了指定代理、还没存进地址，或改了地址还没保存：写明此刻照旧按什么走
        let edited = self.address.read(cx).edited();
        let unsaved = match (self.mode, &self.proxy) {
            (Mode::Custom, Proxy::System) => Some(
                tr!(
                    "保存前仍跟随系统",
                    "儲存前仍跟隨系統",
                    "Using the system proxy until saved"
                )
                .to_owned(),
            ),
            (Mode::Custom, Proxy::Direct) => Some(
                tr!(
                    "保存前仍为直连",
                    "儲存前仍為直接連線",
                    "Using a direct connection until saved"
                )
                .to_owned(),
            ),
            (Mode::Custom, Proxy::Url(url)) if edited => Some(tr_format!(
                "更改尚未保存，仍使用 {}",
                "更改尚未儲存，仍使用 {}",
                "Unsaved changes. Still using {}",
                hs_m3u8_core::bare_url(url)
            )),
            _ => None,
        };
        let chip = |id: &'static str, label: &'static str, mode: Mode, cx: &mut Context<Self>| {
            widgets::chip(
                id,
                label,
                self.mode == mode,
                Toward::Right,
                cx.listener(move |this, _, _, cx| this.pick(mode, cx)),
            )
        };
        let now = |value: String| {
            widgets::stats(vec![Stat::text(tr!("当前", "目前", "Current"), value)], 1)
        };
        let line = match self.mode {
            Mode::System => self.system.as_ref().map(|route| match route {
                Route::Proxy(proxy, source) => {
                    let source = crate::route::source_name(source);
                    now(tr_format!(
                        "{proxy}（{source}）",
                        "{proxy}（{source}）",
                        "{proxy} ({source})"
                    ))
                }
                Route::Direct => now(tr!(
                    "直连 · 系统未设置代理",
                    "直接連線 · 系統未設定代理伺服器",
                    "Direct · No system proxy"
                )
                .to_owned()),
                Route::Broken(why) => widgets::error_text(why.clone()),
            }),
            Mode::Direct => Some(now(tr!("不使用代理", "不使用代理", "No proxy").to_owned())),
            Mode::Custom => Some(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(self.address.clone())
                    .children(unsaved.map(widgets::caption)),
            ),
        };
        row(
            tr!("代理", "代理", "Proxy"),
            Some(tr!("用于探测、下载与内置网页；BT 的代理在「BT」中设置", "用於探測、下載與內建網頁；BT 的代理在「BT」中設定", "For detection, downloads and web pages. Set the BT proxy under BT.")),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(chip("proxy-system", tr!("跟随系统", "跟隨系統", "System default"), Mode::System, cx))
                    .child(chip("proxy-direct", tr!("直连", "直接連線", "Direct"), Mode::Direct, cx))
                    .child(chip("proxy-custom", tr!("指定代理", "指定代理", "Custom"), Mode::Custom, cx)),
            )
            .children(line)
            .children(self.proxy_error.clone().map(widgets::error_text))
            .child(widgets::caption(
                match solen_webview::custom_proxy_supported() {
                    Ok(()) if solen_webview::PROXY_FIXED_FOR_PROCESS => tr!("下载暂停再继续后生效。内置网页切换系统代理需重启应用，其他更改需关闭所有网页后重新打开", "下載暫停再繼續後生效。內建網頁切換系統代理需重新啟動應用程式，其他變更需關閉所有網頁後重新開啟", "Pause and resume downloads to apply. Restart Solen to switch web pages to or from the system proxy. Otherwise close and reopen all pages.").to_owned(),
                    Ok(()) => tr!("下载暂停再继续后生效。内置网页需全部关闭后重新打开", "下載暫停再繼續後生效。內建網頁需全部關閉後重新開啟", "Pause and resume downloads to apply. Close and reopen all pages.").to_owned(),
                    Err(reason) => tr_format!("下载中的任务暂停再继续后生效；{reason}，直连或指定代理时内置网页无法打开", "下載中的任務暫停再繼續後生效；{reason}，直接連線或指定代理時內建網頁無法開啟", "Pause and resume downloads to apply. {reason}. Web pages are unavailable with direct or custom connections."
                    ),
                },
            )),
        )
    }

    /// 「保存到」一行。
    pub(super) fn render_folder(&self, cx: &mut Context<Self>) -> Div {
        let folder = self.tasks.read(cx).folder();
        let folder_shown = crate::format::path(folder, self.home.as_deref());
        let folder_full: SharedString = folder.display().to_string().into();
        row(
            tr!("保存到", "儲存到", "Save to"),
            Some(tr!(
                "新建任务的默认位置，每个任务可单独更改",
                "新建任務的預設位置，每個任務可單獨更改",
                "Default folder for new tasks. Each task can use a different folder."
            )),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            widgets::field(folder_shown)
                                .id("settings-folder-path")
                                .flex_1()
                                .min_w_0()
                                .tooltip(move |window, cx| {
                                    let tip = folder_full.clone();
                                    Tooltip::element(move |_, _| {
                                        div()
                                            .max_w(px(520.))
                                            .text_size(px(12.))
                                            .text_color(theme::ink())
                                            .child(tip.clone())
                                    })
                                    .build(window, cx)
                                }),
                        )
                        .child(
                            Button::new(
                                "settings-folder",
                                tr!("更改", "更改", "Change"),
                                Kind::Secondary,
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.change_folder(cx))),
                        ),
                )
                .children(self.folder_error.clone().map(widgets::error_text)),
        )
    }
}
