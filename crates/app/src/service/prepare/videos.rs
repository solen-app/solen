//! 探测结果只在准备期间留在内存。补充来源不提交草稿，也不替换原候选的请求头。
use super::*;
use crate::page::{Stream, drop_parts, probe_video};

impl super::super::Handle {
    pub fn has_video_choices(&self, id: TaskId) -> bool {
        lock(&self.shared.video_choices).contains_key(&id)
    }

    /// 将用户选定的同页视频作为一个任务交接，网页本身不继承媒体请求头。
    pub fn choose_browser_video(
        &self,
        page: crate::BrowserSubmission,
        videos: Vec<BrowserVideo>,
        at: i64,
    ) -> tokio::task::JoinHandle<Result<Task, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            let http = |url: &Url| {
                matches!(url.scheme(), "http" | "https")
                    && url.username().is_empty()
                    && url.password().is_none()
            };
            if !http(&page.url) || !page.headers.is_empty() || !(1..=64).contains(&videos.len()) {
                return Err(Error::InvalidInput("视频来源或数量无效".to_owned()));
            }
            for video in &videos {
                if !http(&video.url)
                    || video
                        .label
                        .as_ref()
                        .is_some_and(|s| s.chars().count() > 100 || s.contains(char::is_control))
                {
                    return Err(Error::InvalidInput("视频地址无效".to_owned()));
                }
                for (name, value) in &video.headers {
                    check_option_header(name, value).map_err(Error::InvalidInput)?;
                    if !(name.eq_ignore_ascii_case("user-agent")
                        || name.eq_ignore_ascii_case("referer")
                            && value == &format!("{}/", page.url.origin().ascii_serialization())
                        || name.eq_ignore_ascii_case("cookie")
                            && video.frame_id == Some(0)
                            && page.url.origin() == video.url.origin())
                    {
                        return Err(Error::InvalidInput("视频请求头不适用于此来源".to_owned()));
                    }
                }
            }
            shared
                .add_starting(
                    Intake {
                        url: page.url.clone(),
                        folder: page.folder,
                        headers: Vec::new(),
                    },
                    at,
                    AddMeta {
                        expires_at: None,
                        auto_categorize: page.auto_categorize,
                        source_page: Some(page.url),
                        source_browser: Some(page.browser),
                        suggested_filename: None,
                        incognito: page.incognito,
                        proxy: Default::default(),
                        force_auto_number: false,
                        plugin_account: None,
                        redownload_preset: None,
                    },
                    Entry::Browser(videos),
                )
                .await
        })
    }
}

impl Shared {
    pub(in crate::service) fn saved_videos(&self, id: TaskId) -> Option<Asked> {
        lock(&self.video_choices).get(&id).cloned()
    }

    pub(super) fn video_failure(
        &self,
        id: TaskId,
        source: StreamSource,
        failure: Failure,
    ) -> Result<Next, Stop> {
        let Some(mut previous) = self.saved_videos(id) else {
            return Err(Stop::Failed(failure));
        };
        let url = self.get(id).map_err(|error| Stop::of(&error))?.spec.url;
        if let Offer::Streams(options) = &mut previous.offer
            && let Some(item) = options.iter_mut().find(|item| {
                (item.source == source
                    || matches!(
                        (&item.source, &source),
                        (StreamSource::PluginSearch(_), StreamSource::PluginSearch(_))
                    ))
                    && item.url == url
                    && item.probed.is_err()
            })
        {
            item.source = source;
            item.probed = Err(failure.message);
        } else {
            previous.push_video(
                source,
                Origin {
                    url,
                    headers: Vec::new(),
                    title: None,
                    quality: None,
                },
                Err(failure.message),
                None,
                None,
            );
        }
        Ok(Next::ask(previous))
    }

    pub(super) async fn browser_videos(
        &self,
        flow: &Flow,
        videos: Vec<BrowserVideo>,
    ) -> Result<Next, Stop> {
        let (task, _, settings) = self.unsettled(flow)?;
        if videos.is_empty() {
            return Asked::plain(Offer::Streams(Vec::new())).with_video(
                StreamSource::PrivateExpired,
                Origin {
                    url: task.spec.url,
                    quality: None,
                    headers: Vec::new(),
                    title: None,
                },
                Err("请从私密窗口重新选片".to_owned()),
            );
        }
        let own = self.effective_headers(task.id, &task.spec.headers);
        let mut probes = tokio::task::JoinSet::new();
        for (index, mut video) in videos.into_iter().enumerate() {
            if video.frame_id == Some(0) && task.spec.url.origin() == video.url.origin() {
                video.headers = crate::page::overridden(video.headers, &own);
            }
            let mut found = Found::new(Stream {
                url: video.url,
                frame: None,
                top: Some(task.spec.url.clone()),
                agent: String::new(),
                label: video.label,
            });
            let permits = self.prepare_permits.clone();
            let engine = self.engine.clone();
            let proxy = settings.proxy.clone();
            let preference = crate::preference::probe_preference(&settings);
            probes.spawn(async move {
                let _permit = permits.acquire().await.expect("准备期间信号量保持开放");
                found.check =
                    probe_video(&engine, proxy, preference, &found.url, video.headers).await;
                (index, video.frame_id, found)
            });
        }
        let mut probed = Vec::new();
        while let Some(item) = probes.join_next().await {
            probed.push(item.expect("候选探测任务不应中途退出"));
        }
        // 探测完成顺序不影响默认选择。没有框架编号的每条单列。
        probed.sort_by_key(|(index, _, _)| *index);
        let mut groups = BTreeMap::new();
        for (index, frame, found) in probed {
            let group = (frame, frame.is_none().then_some(index));
            groups.entry(group).or_insert_with(Vec::new).push(found);
        }
        let mut found = Vec::new();
        for mut group in groups.into_values() {
            drop_parts(&mut group);
            found.extend(group);
        }
        let mut asked = Asked::streams(found, None, &settings);
        if let Offer::Streams(options) = &mut asked.offer {
            for item in options {
                item.source = StreamSource::Browser;
            }
        }
        Ok(Next::ask(asked))
    }

    /// 补充解析返回的 HTTP 地址只作为候选探测，保留原网页地址与登录上下文。
    pub(super) async fn redirect_video(
        &self,
        task: &Task,
        settings: &Settings,
        plugin: String,
        redirect: Redirect,
        previous: Asked,
        effective: &[(String, String)],
    ) -> Result<Next, Stop> {
        let url = Url::parse(&redirect.url)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .ok_or_else(|| Stop::failed(FailureKind::Plugin, "插件未返回视频地址"))?;
        for (name, value) in &redirect.headers {
            check_option_header(name, value).map_err(|e| Stop::failed(FailureKind::Plugin, e))?;
        }
        let headers = merge_redirect_headers(&task.spec.url, &url, effective, &redirect.headers);
        self.supplement_video(
            settings,
            previous,
            StreamSource::Plugin(plugin),
            Origin {
                url,
                headers,
                title: None,
                quality: Some((settings.web_preference, settings.max_height)),
            },
        )
        .await
    }

    pub(in crate::service) async fn supplement_video(
        &self,
        settings: &Settings,
        previous: Asked,
        source: StreamSource,
        mut origin: Origin,
    ) -> Result<Next, Stop> {
        let _permit = self
            .prepare_permits
            .acquire()
            .await
            .map_err(|_| Stop::Cancelled)?;
        let check = probe_video(
            &self.engine,
            settings.proxy.clone(),
            crate::preference::probe_preference(settings),
            &origin.url,
            std::mem::take(&mut origin.headers),
        )
        .await;
        let probed = match check {
            Check::Ready { media, headers, .. } => {
                origin.headers = headers;
                Ok(media)
            }
            Check::Failed { reason, .. } => Err(reason),
            _ => unreachable!("探测已结束"),
        };
        previous.with_video(source, origin, probed)
    }
}

impl Asked {
    pub(in crate::service) fn only_video(&self) -> Option<(&StreamMedia, &Origin)> {
        let Offer::Streams(options) = &self.offer else {
            unreachable!("候选列表必须为选片状态")
        };
        let mut usable = options
            .iter()
            .zip(&self.streams)
            .filter_map(|(option, origin)| option.probed.as_ref().ok().zip(origin.as_ref()));
        let first = usable.next()?;
        usable.next().is_none().then_some(first)
    }

    pub(super) fn with_video(
        mut self,
        source: StreamSource,
        origin: Origin,
        probed: Result<StreamMedia, String>,
    ) -> Result<Next, Stop> {
        let mut more = Self::plain(Offer::Streams(Vec::new()));
        let label = origin.title.clone();
        more.push_video(source, origin, probed, label, None);
        self.append_videos(more)?;
        Ok(Next::ask(self))
    }

    pub(super) fn into_videos(self, task: &Task, shared: &Shared) -> Option<Self> {
        match self.offer {
            Offer::Streams(_) => Some(self),
            Offer::WebQuality(resolved) => Some(Self::web_video(
                task,
                resolved,
                self.origin.map_or_else(
                    || shared.effective_headers(task.id, &task.spec.headers),
                    |origin| origin.headers,
                ),
            )),
            _ => None,
        }
    }

    pub(super) fn web_video(
        task: &Task,
        resolved: Box<Resolved>,
        mut headers: Vec<(String, String)>,
    ) -> Self {
        let mut asked = Self::plain(Offer::Streams(Vec::new()));
        headers.retain(|(name, _)| name.eq_ignore_ascii_case("cookie"));
        let origin = Origin {
            url: task.spec.url.clone(),
            headers,
            title: None,
            quality: None,
        };
        asked.push_video(
            StreamSource::Plugin(resolved.plugin.clone()),
            origin,
            Ok(StreamMedia::Web(resolved.into())),
            None,
            None,
        );
        asked
    }

    pub(in crate::service) fn push_video(
        &mut self,
        source: StreamSource,
        origin: Origin,
        probed: Result<StreamMedia, String>,
        label: Option<String>,
        frame: Option<Url>,
    ) {
        let Offer::Streams(options) = &mut self.offer else {
            unreachable!("只向选片列表补充候选")
        };
        let option = StreamOption {
            source,
            url: origin.url.clone(),
            label,
            probed,
        };
        self.streams.push(option.probed.is_ok().then_some(origin));
        self.frames.push(frame);
        options.push(option);
    }

    /// 原候选顺序不变。仅合并同一来源、同一框架、请求上下文和探测结果均相同的重复报告。
    pub(super) fn append_videos(&mut self, more: Asked) -> Result<(), Stop> {
        let (Offer::Streams(options), Offer::Streams(incoming)) = (&mut self.offer, more.offer)
        else {
            unreachable!("补充来源两侧都是选片列表")
        };
        for ((next, origin), frame) in incoming.into_iter().zip(more.streams).zip(more.frames) {
            if let Some(index) = options
                .iter()
                .zip(&self.streams)
                .zip(&self.frames)
                .position(|((old, stored), context)| {
                    old.source == next.source
                        && old.url == next.url
                        && old.probed == next.probed
                        && context == &frame
                        && stored.as_ref().map(|s| (&s.headers, &s.title))
                            == origin.as_ref().map(|s| (&s.headers, &s.title))
                })
            {
                self.streams[index] = origin;
                continue;
            }
            if options.len() >= 200 {
                return Err(Stop::failed(
                    FailureKind::Unsupported,
                    "视频候选超过 200 条",
                ));
            }
            options.push(next);
            self.streams.push(origin);
            self.frames.push(frame);
        }
        Ok(())
    }
}
