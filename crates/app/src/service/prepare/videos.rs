//! 候选缓存在本次会话中，补充来源不提交草稿，也不替换原候选的请求头。
use super::*;
use crate::page::{Stream, drop_parts, probe_video};

impl super::super::Handle {
    /// 只读当前选片列表中已验证的 MP4。界面拿不到签名 URL 对应的凭据。
    /// 限制单次预览的流量，选项切换时释放句柄即可中止请求。
    pub fn preview_track(
        &self,
        id: TaskId,
        index: usize,
    ) -> tokio_util::task::AbortOnDropHandle<Result<String, Error>> {
        use base64::Engine as _;
        let shared = self.shared.clone();
        tokio_util::task::AbortOnDropHandle::new(self.runtime().spawn(async move {
            let (mut source, info, limit) = {
                let offers = lock(&shared.offers);
                let asked = offers.get(&id).ok_or(Error::NotFound(id))?;
                let Offer::Streams(items) = &asked.offer else {
                    return Err(Error::NotFound(id));
                };
                let item = items.get(index).ok_or(Error::NotFound(id))?;
                let file = item.file().ok_or(Error::NotFound(id))?;
                let tracks = item.tracks().ok_or(Error::NotFound(id))?;
                let origin = asked.streams[index]
                    .as_ref()
                    .expect("已探测文件保留请求上下文");
                let mut source = hs_m3u8_core::Source::new(origin.url.clone());
                source.http.headers.clone_from(&origin.headers);
                (
                    source,
                    file.info.clone(),
                    if tracks.video.is_some() {
                        2 << 20
                    } else {
                        256 << 10
                    },
                )
            };
            source.http.proxy = shared.get(id)?.proxy.effective(shared.settings()?.proxy);
            let bytes = tokio::time::timeout(
                std::time::Duration::from_secs(8),
                crate::file::media_bytes(&source, &info, 0, limit),
            )
            .await
            .map_err(|_| Error::TimedOut {
                action: crate::error::TimeoutAction::Network,
                after: std::time::Duration::from_secs(8),
            })??;
            Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
        }))
    }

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
    pub(super) fn select_only_video(&mut self) -> Option<(&StreamMedia, &Origin)> {
        let Offer::Streams(options) = &mut self.offer else {
            unreachable!("候选列表必须为选片状态")
        };
        let mut usable = options
            .iter_mut()
            .zip(&self.streams)
            .filter(|(option, origin)| option.probed.is_ok() && origin.is_some());
        let (option, origin) = usable.next()?;
        if usable.next().is_some() {
            return None;
        }
        option.previous = true;
        option.probed.as_ref().ok().zip(origin.as_ref())
    }

    pub(super) fn selected_from_page(&self) -> bool {
        let Offer::Streams(options) = &self.offer else {
            return false;
        };
        let mut selected = options.iter().filter(|option| option.previous).peekable();
        selected.peek().is_some()
            && selected
                .all(|option| matches!(option.source, StreamSource::Page | StreamSource::Browser))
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
            paired_audio: None,
            previous: false,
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
        // 先计算新下标，避免视频指向列表中后出现、又被去重的音轨。
        let same = |a: usize, b: usize| {
            let old = &options[a];
            let new = &incoming[b];
            fn context(origin: &Origin) -> (&[(String, String)], &Option<String>) {
                (&origin.headers, &origin.title)
            }
            old.source == new.source
                && old.url == new.url
                && old.probed == new.probed
                && self.frames[a] == more.frames[b]
                && self.streams[a].as_ref().map(context) == more.streams[b].as_ref().map(context)
        };
        let mut next = options.len();
        let indices: Vec<_> = incoming
            .iter()
            .enumerate()
            .map(|(b, item)| {
                options
                    .iter()
                    .enumerate()
                    .position(|(a, old)| {
                        same(a, b)
                            && match (old.paired_audio, item.paired_audio) {
                                (None, None) => true,
                                (Some(x), Some(y)) => same(x, y),
                                _ => false,
                            }
                    })
                    .unwrap_or_else(|| {
                        let i = next;
                        next += 1;
                        i
                    })
            })
            .collect();
        if next > 200 {
            return Err(Stop::failed(
                FailureKind::Unsupported,
                "视频候选超过 200 条",
            ));
        }
        for (i, ((mut item, origin), frame)) in incoming
            .into_iter()
            .zip(more.streams)
            .zip(more.frames)
            .enumerate()
        {
            if indices[i] < options.len() {
                self.streams[indices[i]] = origin;
                continue;
            }
            item.paired_audio = item.paired_audio.map(|index| indices[index]);
            options.push(item);
            self.streams.push(origin);
            self.frames.push(frame);
        }
        Ok(())
    }
}

impl StreamOption {
    pub fn file(&self) -> Option<&crate::page::MediaFile> {
        if let Ok(StreamMedia::File(file)) = &self.probed {
            Some(file)
        } else {
            None
        }
    }

    pub fn tracks(&self) -> Option<crate::page::Tracks> {
        self.file()?.tracks.ok()
    }
}
use crate::store::PageTrack;
use solen_plugin::{FormatKey, Track};

impl Asked {
    pub(super) fn selected_tracks(&self) -> Result<[PageTrack; 2], Error> {
        let Offer::Streams(options) = &self.offer else {
            unreachable!("选片任务保留原候选")
        };
        let track = |audio: bool| {
            let (file, origin) = options
                .iter()
                .zip(&self.streams)
                .find_map(|(option, origin)| {
                    let tracks = option.tracks()?;
                    (option.previous
                        && if audio {
                            tracks.audio_only()
                        } else {
                            tracks.video_only()
                        })
                    .then_some(())?;
                    Some((option.file()?, origin.as_ref()?))
                })
                .ok_or_else(|| Error::Corrupt("缺少选中的音视频轨道".into()))?;
            Ok::<_, Error>(PageTrack {
                url: origin.url.to_string(),
                headers: origin.headers.clone(),
                length: file.length,
                accepts_ranges: file.accepts_ranges,
                etag: file.etag.clone(),
                last_modified: file.last_modified.clone(),
            })
        };
        Ok([track(false)?, track(true)?])
    }
}

pub(super) fn pair_draft(
    task: &Task,
    options: &[StreamOption],
    title: Option<&str>,
    index: usize,
    audio: usize,
    folder: PathBuf,
) -> Result<Draft, Error> {
    let video = options
        .get(index)
        .filter(|o| o.tracks().is_some_and(|t| t.video_only()));
    let sound = options
        .get(audio)
        .filter(|o| o.tracks().is_some_and(|t| t.audio_only()));
    let (Some(v), Some(a)) = (video, sound) else {
        return Err(Error::InvalidInput("请选择独立的视频轨和音频轨".into()));
    };
    let key = |item: &StreamOption, audio: bool| FormatKey {
        id: crate::file::sha256_hex(item.url.as_str()),
        video: if audio { Track::Absent } else { Track::Unknown },
        audio: if audio { Track::Unknown } else { Track::Absent },
        height: item.tracks().and_then(|t| t.video.map(|s| s.1)),
        size: item.file().and_then(|f| f.length),
        language: None,
        ext: Some(if audio { "m4a" } else { "mp4" }.into()),
    };
    let video = key(v, false);
    let audio = key(a, true);
    if video.id == audio.id
        || video
            .size
            .zip(audio.size)
            .is_some_and(|(v, a)| v.checked_add(a).is_none())
    {
        return Err(Error::InvalidInput("音视频地址或大小无效".into()));
    }
    Ok(Draft {
        url: task.spec.url.clone(),
        headers: vec![],
        folder,
        source_page: Some(task.spec.url.clone()),
        source_browser: task.spec.source_browser,
        overwrite: false,
        auto_number: false,
        custom_name: None,
        plugin_account: None,
        kind: DraftKind::Web(Box::new(WebDraft {
            plugin: crate::WebSpec::PAGE_TRACKS.into(),
            title: naming::task_title(&task.spec.url, title),
            extractor: "MediaSource".into(),
            video_id: crate::file::sha256_hex(&format!("{}{}", video.id, audio.id)),
            video: Some(video),
            audio: Some(audio),
            container: crate::web::Container::Mp4,
            ext: "mp4".into(),
        })),
    })
}

impl super::super::Handle {
    /// 从原候选另存。重启或缓存淘汰后显式回到来源页，不会自动采用第一个视频。
    pub fn reselect_video(
        &self,
        id: TaskId,
        at: i64,
    ) -> tokio::task::JoinHandle<Result<Task, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            let task = shared.get(id)?;
            if task.private_headers {
                return Err(Error::PrivateVideo);
            }
            let page = task
                .spec
                .source_page
                .clone()
                .filter(|_| task.can_reselect_video())
                .ok_or_else(|| Error::InvalidInput("该任务没有可重选的视频来源".into()))?;
            let folder = task
                .spec
                .outputs()
                .first()
                .and_then(|path| path.parent())
                .ok_or(Error::NotFound(id))?
                .to_owned();
            let choices = lock(&shared.video_history)
                .iter()
                .find(|(key, _)| *key == id)
                .map(|(_, choices)| choices.clone());
            let choices = choices.filter(|_| !crate::is_expired_download(&task));
            shared
                .add_starting(
                    Intake {
                        url: page.clone(),
                        folder,
                        headers: Vec::new(),
                    },
                    at,
                    AddMeta {
                        expires_at: None,
                        auto_categorize: false,
                        source_page: Some(page),
                        source_browser: task.spec.source_browser,
                        suggested_filename: None,
                        incognito: false,
                        proxy: task.proxy,
                        force_auto_number: false,
                        plugin_account: None,
                        redownload_preset: None,
                    },
                    choices.map_or(Entry::Page, |choices| Entry::Return(Box::new(choices))),
                )
                .await
        })
    }
}
