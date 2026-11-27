//! 新建页右边的检查面板：标题与主机；探测中为进行到哪一步与请求经哪里走；认出播放列表为探测结果的读数、清晰度之外
//! 的选择（音轨、输出、保存位置、请求头）与开始；认出文件为大小、类型、能否续传与保存位置、请求头、开始；探测失败为
//! 错误与能做的事（改请求头、重新探测、网页视频要登录或被拦截时到网页里登录、在网页里找视频流）；磁力链接取种子信息时为连着的节点数，取到后（种子
//! 文件读到后）为大小、要下的文件、保存位置与开始。磁力链接在这几步都可以改用 PikPak 云离线。地址是网页时：yt-dlp
//! 解析中只写请求经哪里走，组件没装时为安装与进度，解析出来后为时长、上传者、画质选项、保存位置与开始（见 web.rs）。

use gpui_kit::{AnyElement, Context, Div, IntoElement, ParentElement as _, Styled as _, div, px};
use gpui_kit::{InteractiveElement as _, StatefulInteractiveElement as _};
use hs_dlx_app::{Failure, FailureKind, MetadataProgress, OutputKind};
use hs_m3u8_core::{FileInfo, Probe};

use super::{NewTask, NewTaskEvent, PageCheck, Probing, Route, TorrentChoice};

/// 磁力链接取种子信息多久还没有节点时提示去检测网络。
const NO_PEERS_HINT: std::time::Duration = std::time::Duration::from_secs(60);
use crate::disk_access;
use crate::format;
use crate::theme;
use crate::ui;
use crate::widgets::{self, Button, Kind, Size, Stat, Step, Toward};

impl NewTask {
    pub(super) fn render_inspector(&self, cx: &mut Context<Self>) -> Div {
        let host = crate::format::source(&self.url);
        let title = self.title.clone();
        match &self.probing {
            Probing::Metadata(progress) => self.metadata_inspector(title, host, progress, cx),
            Probing::Torrent(choice) => self.torrent_inspector(title, host, choice, cx),
            Probing::Failed(failure) if self.is_torrent() => {
                self.torrent_failed_inspector(title, host, failure, cx)
            }
            // 探测是一次请求，中间没有可报的步骤：表盘写探测了多久，这里只写请求经哪里走
            Probing::Running => ui::inspector(
                title,
                host,
                self.reads_with_route(Vec::new()),
                [self.cancel(Kind::Secondary, cx)],
            ),
            Probing::Failed(_) if self.page_check == PageCheck::Opening => ui::inspector(
                title,
                host,
                [widgets::steps(
                    [
                        ("取到的不是播放列表".into(), Step::Done),
                        ("在网页里打开，看是不是网页".into(), Step::Now),
                    ],
                    theme::accent(),
                )
                .into_any_element()],
                [self.cancel(Kind::Secondary, cx)],
            ),
            Probing::Failed(failure) => self.failed_inspector(title, host, failure, cx),
            Probing::Ready(probe) => self.ready_inspector(title, host, probe, cx),
            Probing::File(info) => self.file_inspector(title, host, info, cx),
            Probing::Resolving => ui::inspector(
                title,
                host,
                self.reads_with_route(Vec::new()),
                [self.cancel(Kind::Secondary, cx)],
            ),
            Probing::NeedsWeb(state) => self.needs_web_inspector(title, host, state, cx),
            Probing::Web(choice) => self.web_inspector(title, host, choice, cx),
        }
    }

    /// 退出新建页的按钮，独占底栏一行。
    pub(super) fn cancel(&self, tone: Kind, cx: &mut Context<Self>) -> AnyElement {
        Button::new("cancel", "取消", tone)
            .on_click(cx.listener(|_, _, _, cx| cx.emit(NewTaskEvent::Dismissed)))
            .w_full()
            .into_any_element()
    }

    /// 「网络」一格：这个地址的请求经哪个代理或为什么直连；代理用不了时为「用不了」与原因。还没读到系统代理时为 None。
    fn route(&self) -> Option<(Stat, Option<String>)> {
        let (value, broken) = match self.route.as_ref()? {
            Route::Proxy(proxy, source) => (format!("经 {proxy}（{source}）"), None),
            Route::Direct(why) => (format!("直连 · {why}"), None),
            Route::Broken(why) => ("用不了".to_owned(), Some(why.clone())),
        };
        Some((Stat::text("网络", value), broken))
    }

    /// 读数 `cells`，后面接一格「网络」（读到系统代理之后），代理用不了时下面写原因。两样都没有时为 None。
    pub(super) fn reads_with_route(&self, mut cells: Vec<Stat>) -> Option<AnyElement> {
        let (route, broken) = self.route().unzip();
        cells.extend(route);
        if cells.is_empty() {
            return None;
        }
        let shown = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(widgets::stats(cells, 2))
            .children(broken.flatten().map(widgets::error_text))
            .into_any_element();
        Some(shown)
    }

    /// 探测失败：错误、这类失败怎么办（见 [`format::failure`]；要登录时换成怎么登录）、看过不是网页的说明、请求经哪里
    /// 走、缺请求头时的编辑框；底栏是重新探测与另找。被拒或取到错误页的多半缺请求头，改了再探测；再试也一样的不给重新
    /// 探测。网页视频要登录时主按钮是到网页里登录（嗅探页里登录、回到视频页后点「解析网页视频」，带着登录后的 Cookie
    /// 解析；从嗅探页来的回嗅探页），另给重新探测（在常用的浏览器里登录了、或在设置里选了从浏览器读之后，再解析时现
    /// 读）；被拦截时另给到网页里登录。不是从嗅探页来的还可以在网页里打开它找视频流。
    fn failed_inspector(
        &self,
        title: String,
        host: String,
        failure: &Failure,
        cx: &mut Context<Self>,
    ) -> Div {
        let headers = failure.kind.headers_likely_missing();
        let needs_login = failure.kind == FailureKind::WebLogin;
        let login = needs_login && !self.from_sniff;
        let again = headers || failure.kind.retry_helps();
        let mut body =
            vec![widgets::error_note("copy-failure", failure.message.clone()).into_any_element()];
        if !needs_login {
            body.push(widgets::note(format::failure(failure.kind).1, false).into_any_element());
        }
        // 读不了浏览器的数据：失败的说明里已写了怎么开权限，这里给直达的按钮
        if failure.kind == FailureKind::WebCookies && self.tasks.read(cx).cookies_denied().is_some()
        {
            body.extend(disk_access::button().map(IntoElement::into_any_element));
        }
        if let PageCheck::NotPage(note) = &self.page_check {
            body.push(widgets::note(note.clone(), false).into_any_element());
        }
        if needs_login {
            let how = if self.from_sniff {
                "回到网页里登录，回到视频页后再点顶上的「解析网页视频」；或在设置的「网页视频 → 登录信息」里选你常用的浏览器（已选的在它里面登录这个网站），再点重新探测"
            } else {
                "在打开的网页里登录，回到视频页后点顶上的「解析网页视频」；或在设置的「网页视频 → 登录信息」里选你常用的浏览器（已选的在它里面登录这个网站），再点重新探测"
            };
            body.push(widgets::note(how.to_owned(), false).into_any_element());
        }
        body.extend(self.reads_with_route(Vec::new()));
        if headers {
            body.push(
                group("请求头", [self.headers.clone().into_any_element()]).into_any_element(),
            );
        }
        let mut foot = Vec::new();
        if login {
            let url = self.url.clone();
            foot.push(
                Button::new("login", "到网页里登录", Kind::Warn)
                    .size(Size::Large)
                    .w_full()
                    .on_click(
                        cx.listener(move |_, _, _, cx| cx.emit(NewTaskEvent::Sniff(url.clone()))),
                    )
                    .into_any_element(),
            );
        } else if needs_login {
            // 从嗅探页来的：退出新建页即回到嗅探页
            foot.push(
                Button::new("back-to-page", "回到网页里登录", Kind::Warn)
                    .size(Size::Large)
                    .w_full()
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(NewTaskEvent::Dismissed)))
                    .into_any_element(),
            );
        } else if again {
            foot.push(
                Button::new("reprobe", "重新探测", Kind::Warn)
                    .size(Size::Large)
                    .w_full()
                    .on_click(cx.listener(|this, _, window, cx| this.reprobe(window, cx)))
                    .into_any_element(),
            );
        }
        let mut row = Vec::new();
        if needs_login && again {
            row.push(
                Button::new("reprobe", "重新探测", Kind::Secondary)
                    .on_click(cx.listener(|this, _, window, cx| this.reprobe(window, cx)))
                    .flex_1()
                    .into_any_element(),
            );
        }
        if !self.from_sniff && !needs_login {
            let url = self.url.clone();
            row.push(
                Button::new(
                    "sniff",
                    if failure.kind == FailureKind::WebBlocked {
                        "到网页里登录"
                    } else {
                        "在网页里找视频流"
                    },
                    Kind::Secondary,
                )
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(NewTaskEvent::Sniff(url.clone()))))
                .flex_1()
                .into_any_element(),
            );
        }
        // 没有别的按钮时「返回」独占一行，描边
        let alone = row.is_empty();
        let back = Button::new(
            "dismiss",
            "返回",
            if alone { Kind::Secondary } else { Kind::Text },
        )
        .on_click(cx.listener(|_, _, _, cx| cx.emit(NewTaskEvent::Dismissed)));
        row.push(if alone { back.flex_1() } else { back }.into_any_element());
        foot.push(div().flex().gap(px(10.)).children(row).into_any_element());
        ui::inspector(title, host, body, foot)
    }

    /// 认出文件时：大小、类型、能否续传与网络的读数，保存位置、请求头，开始。
    fn file_inspector(
        &self,
        title: String,
        host: String,
        info: &FileInfo,
        cx: &mut Context<Self>,
    ) -> Div {
        let cells: Vec<Stat> = vec![
            Stat::new(
                "大小",
                info.length
                    .map_or_else(|| "不知道".to_owned(), format::bytes),
            ),
            Stat::text(
                "类型",
                info.content_type
                    .clone()
                    .unwrap_or_else(|| "不知道".to_owned()),
            ),
            Stat::text(
                "续传",
                if info.accepts_ranges {
                    "支持，可多个连接"
                } else {
                    "不支持，中断后从头下"
                },
            ),
        ];
        let mut body: Vec<AnyElement> = self.reads_with_route(cells).into_iter().collect();
        body.push(self.folder_group(cx).into_any_element());
        body.push(group("请求头", [self.headers.clone().into_any_element()]).into_any_element());
        let headline = if self.creating {
            "正在开始…".to_owned()
        } else {
            "开始下载".to_owned()
        };
        let detail = match info.length {
            Some(length) => format!("{} · {}", self.title, format::bytes(length)),
            None => self.title.clone(),
        };
        let mut foot: Vec<AnyElement> = self
            .error
            .clone()
            .map(|error| widgets::error_text(error).into_any_element())
            .into_iter()
            .collect();
        foot.push(
            Button::new("start", headline, Kind::Primary)
                .size(Size::Large)
                .w_full()
                .detail(detail)
                .disabled(self.creating)
                .on_click(cx.listener(|this, _, window, cx| this.start(window, cx)))
                .into_any_element(),
        );
        if !self.creating {
            foot.push(self.cancel(Kind::Text, cx));
        }
        ui::inspector(title, host, body, foot)
    }

    /// 磁力链接取种子信息时：连着的节点数；种子文件读的时候什么也没有。
    fn metadata_inspector(
        &self,
        title: String,
        host: String,
        progress: &MetadataProgress,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut body = Vec::new();
        if self.url.scheme() == "magnet" {
            body.push(
                widgets::stats(vec![Stat::new("节点", progress.peers.to_string())], 2)
                    .into_any_element(),
            );
            body.push(
                widgets::note("没有节点有这个种子时会一直找，可随时取消", false).into_any_element(),
            );
            if let Some(error) = &progress.tracker_error {
                body.push(widgets::note(format!("tracker 报错：{error}"), true).into_any_element());
            }
            if let Some(error) = &progress.public_trackers_error {
                body.push(
                    widgets::note(
                        format!("公共 tracker 列表没取到，隔一阵再取：{error}"),
                        true,
                    )
                    .into_any_element(),
                );
            }
            if let Some(problem) = &progress.proxy_problem {
                body.push(widgets::note(format!("BT 代理：{problem}"), true).into_any_element());
            }
            if progress.peers == 0 && self.since.elapsed() >= NO_PEERS_HINT {
                body.push(
                    widgets::note(
                        "一直找不到节点时，可到设置里的「网络检测」看是哪里不通",
                        false,
                    )
                    .into_any_element(),
                );
            }
        }
        let mut foot = self.cloud_offer(cx);
        foot.push(self.cancel(Kind::Secondary, cx));
        ui::inspector(title, host, body, foot)
    }

    /// 磁力链接改用 PikPak 云离线：新建的没成（多为没登录）时的原因与按钮；不是磁力链接、正在新建时为空。存到的位置
    /// 同本机下载。
    fn cloud_offer(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if self.url.scheme() != "magnet" || self.creating {
            return Vec::new();
        }
        let mut offer: Vec<AnyElement> = self
            .error
            .clone()
            .map(|error| widgets::error_text(error).into_any_element())
            .into_iter()
            .collect();
        offer.push(
            Button::new("cloud", "改用 PikPak 云离线", Kind::Secondary)
                .on_click(cx.listener(|this, _, _, cx| this.start_cloud(cx)))
                .into_any_element(),
        );
        offer
    }

    /// 取不到种子信息、读不出种子文件：错误与这类失败怎么办（见 [`format::failure`]），能再试的给再试。
    fn torrent_failed_inspector(
        &self,
        title: String,
        host: String,
        failure: &Failure,
        cx: &mut Context<Self>,
    ) -> Div {
        let body = [
            widgets::error_note("copy-failure", failure.message.clone()).into_any_element(),
            widgets::note(format::failure(failure.kind).1, false).into_any_element(),
        ];
        let mut foot = self.cloud_offer(cx);
        if failure.kind.retry_helps() {
            foot.push(
                Button::new("retry", "再试一次", Kind::Warn)
                    .size(Size::Large)
                    .w_full()
                    .on_click(cx.listener(|this, _, window, cx| this.reprobe(window, cx)))
                    .into_any_element(),
            );
        }
        foot.push(self.cancel(Kind::Secondary, cx));
        ui::inspector(title, host, body, foot)
    }

    /// 取到种子信息后：选了的大小与文件数（私有种子写明只经种子里的 tracker 找节点），要下的文件，保存位置，开始。
    fn torrent_inspector(
        &self,
        title: String,
        host: String,
        choice: &TorrentChoice,
        cx: &mut Context<Self>,
    ) -> Div {
        let (count, bytes) = choice.selected();
        let total: u64 = choice.info.files.iter().map(|file| file.size).sum();
        let cells: Vec<Stat> = vec![
            Stat::new(
                "大小",
                format!("{} / {}", format::bytes(bytes), format::bytes(total)),
            ),
            Stat::new("文件", format!("{count} / {} 个", choice.info.files.len())),
        ];
        let mut body = vec![widgets::stats(cells, 2).into_any_element()];
        if choice.info.private {
            body.push(
                widgets::note("私有种子：只经种子里的 tracker 找节点", false).into_any_element(),
            );
        }
        let all = count == choice.info.files.len();
        let toggle_all = widgets::chip(
            "select-all",
            if all { "全不选" } else { "全选" },
            false,
            Toward::Left,
            cx.listener(move |this, _, _, cx| this.select_all(!all, cx)),
        )
        .into_any_element();
        // 简化：文件逐个画出，种子里有上千个文件时改用只画看得见的那些的列表
        let files = choice
            .info
            .files
            .iter()
            .zip(&choice.wanted)
            .enumerate()
            .map(|(at, (file, wanted))| {
                file_row(at, &file.path, file.size, *wanted)
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_file(at, cx)))
                    .into_any_element()
            });
        body.push(
            group(
                "要下的文件",
                [
                    chips_row([toggle_all]),
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .children(files)
                        .into_any_element(),
                ],
            )
            .into_any_element(),
        );
        body.push(self.folder_group(cx).into_any_element());
        let headline = if self.creating {
            "正在开始…".to_owned()
        } else {
            "开始下载".to_owned()
        };
        let mut foot: Vec<AnyElement> = self
            .error
            .clone()
            .map(|error| widgets::error_text(error).into_any_element())
            .into_iter()
            .collect();
        foot.push(
            Button::new("start", headline, Kind::Primary)
                .size(Size::Large)
                .w_full()
                .detail(format!("{count} 个文件 · {}", format::bytes(bytes)))
                .disabled(self.creating || count == 0)
                .on_click(cx.listener(|this, _, window, cx| this.start(window, cx)))
                .into_any_element(),
        );
        if !self.creating && self.url.scheme() == "magnet" {
            foot.push(
                Button::new("cloud", "改用 PikPak 云离线", Kind::Secondary)
                    .on_click(cx.listener(|this, _, _, cx| this.start_cloud(cx)))
                    .into_any_element(),
            );
        }
        if !self.creating {
            foot.push(self.cancel(Kind::Text, cx));
        }
        ui::inspector(title, host, body, foot)
    }

    /// 「保存到」一组：现在的保存位置与更改。
    pub(super) fn folder_group(&self, cx: &mut Context<Self>) -> Div {
        group(
            "保存到",
            [div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(widgets::field(format::path(&self.folder, self.home.as_deref())).flex_1())
                .child(
                    Button::new("folder", "更改", Kind::Secondary)
                        .on_click(cx.listener(|this, _, _, cx| this.change_folder(cx))),
                )
                .into_any_element()],
        )
    }

    /// 认出播放列表：读数、选择（多了可以滚动）与开始。
    fn ready_inspector(
        &self,
        title: String,
        host: String,
        probe: &Probe,
        cx: &mut Context<Self>,
    ) -> Div {
        let master = probe.master.as_ref();
        let duration = crate::format::probe_duration(probe);
        // （下标、名字、选项上写的、选中）
        let audio_options: Vec<(usize, String, String, bool)> = master
            .map(|m| {
                let group = m.variants[self.variant].audio_group.clone();
                m.audio
                    .iter()
                    .filter(|a| a.separate && Some(&a.group) == group.as_ref())
                    .map(|a| {
                        let name = a
                            .name
                            .clone()
                            .or_else(|| a.language.clone())
                            .unwrap_or_else(|| format!("音轨 {}", a.index + 1));
                        let on = self.audio == Some(a.index) || (self.audio.is_none() && a.default);
                        let label = if a.default {
                            format!("{name} · 默认")
                        } else {
                            name.clone()
                        };
                        (a.index, name, label, on)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let audio_label = audio_options
            .iter()
            .find(|(_, _, _, on)| *on)
            .map(|(_, name, _, _)| name.clone());

        let mut cells: Vec<Stat> = vec![if probe.live {
            Stat::new("类型", "直播")
        } else {
            Stat::new("时长", format::clock(duration))
        }];
        cells.push(Stat::new(
            "清晰度",
            master.map_or_else(|| "单一".to_owned(), |m| format!("{} 档", m.variants.len())),
        ));
        let separate = master.map_or(0, |m| m.audio.iter().filter(|a| a.separate).count());
        if separate > 0 {
            cells.push(Stat::new("音轨", format!("{separate} 条")));
        }
        let mut body: Vec<AnyElement> = self.reads_with_route(cells).into_iter().collect();

        if !audio_options.is_empty() {
            let chips = audio_options.into_iter().map(|(index, _, label, on)| {
                widgets::chip(
                    ("audio", index),
                    label,
                    on,
                    Toward::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.audio = Some(index);
                        cx.notify();
                    }),
                )
                .into_any_element()
            });
            body.push(group("音轨", [chips_row(chips)]).into_any_element());
        }
        let outputs = [OutputKind::Mp4, OutputKind::Hls, OutputKind::Both].map(|kind| {
            widgets::chip(
                crate::format::output(kind),
                crate::format::output(kind),
                self.output == kind,
                Toward::Left,
                cx.listener(move |this, _, _, cx| {
                    this.output = kind;
                    cx.notify();
                }),
            )
            .into_any_element()
        });
        body.push(group("输出", [chips_row(outputs)]).into_any_element());
        body.push(self.folder_group(cx).into_any_element());
        body.push(group("请求头", [self.headers.clone().into_any_element()]).into_any_element());

        let picked = master.map(|m| &m.variants[self.variant]);
        let verb = if probe.live {
            "开始录制"
        } else {
            "开始下载"
        };
        let headline = if self.creating {
            "正在开始…".to_owned()
        } else {
            picked.map_or_else(
                || verb.to_owned(),
                |v| format!("{verb} · {}", format::variant(v)),
            )
        };
        let detail: Vec<String> = [
            picked
                .and_then(|v| v.bandwidth)
                .filter(|_| !probe.live)
                .map(|bw| format::size_bound(bw, duration)),
            audio_label,
            Some(crate::format::output(self.output).to_owned()),
        ]
        .into_iter()
        .flatten()
        .collect();
        let mut foot: Vec<AnyElement> = self
            .error
            .clone()
            .map(|error| widgets::error_text(error).into_any_element())
            .into_iter()
            .collect();
        foot.push(
            Button::new("start", headline, Kind::Primary)
                .size(Size::Large)
                .w_full()
                .detail(detail.join(" · "))
                .disabled(self.creating)
                .on_click(cx.listener(|this, _, window, cx| this.start(window, cx)))
                .into_any_element(),
        );
        // 开始了就不能取消，任务建成后照常出现在任务栏里
        if !self.creating {
            foot.push(self.cancel(Kind::Text, cx));
        }
        ui::inspector(title, host, body, foot)
    }
}

/// 种子里的一个文件：勾选框、相对路径（过长截断）与大小；点整行勾上或去掉。
fn file_row(at: usize, path: &str, size: u64, wanted: bool) -> gpui_kit::Stateful<Div> {
    let mark = div()
        .flex_none()
        .size(px(16.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .border_1()
        .text_size(px(11.));
    let mark = if wanted {
        mark.bg(theme::accent())
            .border_color(theme::accent())
            .text_color(theme::bg())
            .child("✓")
    } else {
        mark.border_color(theme::outline())
    };
    div()
        .id(("torrent-file", at))
        .flex()
        .items_center()
        .gap(px(10.))
        .px(px(8.))
        .py(px(6.))
        .rounded(px(8.))
        .cursor_pointer()
        .hover(|s| s.bg(theme::wash()))
        .child(mark)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(13.))
                .text_color(if wanted { theme::ink() } else { theme::ink_3() })
                .child(path.to_owned()),
        )
        .child(
            div()
                .flex_none()
                .text_size(px(12.))
                .text_color(theme::ink_3())
                .child(format::bytes(size)),
        )
}

/// 带小标题的一组。
pub(super) fn group(title: &'static str, children: impl IntoIterator<Item = AnyElement>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(widgets::caption(title))
        .children(children)
}

/// 一行可换行的选项。
fn chips_row(chips: impl IntoIterator<Item = AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_wrap()
        .gap(px(8.))
        .children(chips)
        .into_any_element()
}
