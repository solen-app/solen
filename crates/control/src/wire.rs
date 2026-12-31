//! 任务、设置与事件在协议里的写法。字段名为 camelCase，取值为 kebab-case；时刻为 Unix 秒，时长为毫秒，大小为字节。

use std::time::Duration;

use hs_m3u8_core::{
    FileProgress, Probe, Progress, Proxy, SegmentCounts, Stage as JobStage, TrackKind,
};
use serde_json::{Value, json};
use solen_app::plugin::{
    HostCompat, HostOverlap, Index, InstallProgress, InstallStage, Isolation, Listing, OptionItem,
    Release, SettingKind,
};
use solen_app::web::{AudioCodec, Choice, Preference, VideoCodec};
use solen_app::{
    Action, Available, CloudPhase, CloudProgress, Event, Inspection, Kind, Offer, OfferState,
    PluginInfo, PluginRepo, PluginSource, PluginState, Recognized, RepoIndex, SeedEnd, Seeding,
    SettingValue, Settings, SiteChoice, Snapshot, Stage, Status, Step, StreamMedia, StreamOption,
    StreamSource, Task, TaskId, Theme, TorrentInfo, TorrentPhase, TorrentProgress, WebProgress,
};

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// `tasks.list` 与 `tasks.get` 给的任务：[`task`] 的内容加上准备的进展或可选项、换源状态与此刻能做的。
pub fn snapshot(snapshot: &Snapshot, lang: solen_app::Language) -> Value {
    let mut value = task(&snapshot.task, lang);
    value["stage"] = snapshot.stage.as_ref().map_or(Value::Null, stage);
    value["actions"] = snapshot
        .plan
        .actions
        .iter()
        .filter_map(|action| action_code(*action))
        .collect();
    value["unconfirmedSource"] = snapshot
        .unconfirmed_source
        .as_ref()
        .map_or(Value::Null, |u| unconfirmed_source(u, lang));
    value["replaceablePlugin"] =
        snapshot
            .replaceable_plugin
            .as_ref()
            .map_or(Value::Null, |(id, name, name_i18n)| {
                json!({
                    "id": id,
                    "name": name,
                    "name_i18n": name_i18n,
                })
            });
    value
}

pub fn unconfirmed_source(
    unconfirmed: &solen_app::UnconfirmedSource,
    lang: solen_app::Language,
) -> Value {
    json!({
        "reasons": unconfirmed
            .reasons
            .iter()
            .map(|r| json!({ "code": r.code(), "text": r.text(lang) }))
            .collect::<Vec<_>>(),
        "downloadedBytes": unconfirmed.downloaded_bytes,
        "suggestedSaveAs": unconfirmed.suggested_save_as,
    })
}

pub fn replace_outcome(outcome: &solen_app::ReplaceOutcome, lang: solen_app::Language) -> Value {
    match outcome {
        solen_app::ReplaceOutcome::Resumed(_) => json!({ "outcome": "resumed" }),
        solen_app::ReplaceOutcome::OpeningPage => json!({ "outcome": "opening-page" }),
        solen_app::ReplaceOutcome::Unconfirmed(u) => json!({
            "outcome": "unconfirmed",
            "unconfirmedSource": unconfirmed_source(u, lang),
        }),
    }
}

/// 经协议能做的操作；只在界面里有意义的为 None。
fn action_code(action: Action) -> Option<&'static str> {
    match action {
        Action::EditHeaders => Some("set-headers"),
        Action::WriteRecorded => Some("write-recorded"),
        Action::SwitchToHls => Some("switch-to-hls"),
        Action::SwitchToMatroska => Some("switch-to-matroska"),
        Action::Resume => Some("resume"),
        Action::InstallPlugin => Some("install-plugin"),
        Action::Pause => Some("pause"),
        Action::Stop => Some("stop"),
        Action::Discard => Some("discard"),
        Action::Forget => Some("forget"),
        Action::DeleteFiles => Some("delete-files"),
        Action::Seed => Some("seed"),
        Action::StopSeeding => Some("stop-seeding"),
        Action::OpenPage => Some("open-page"),
        Action::RequestExtensionCookies => Some("request-extension-cookies"),
        Action::StartNow => Some("start-now"),
        Action::MoveToFront => Some("move-to-front"),
        Action::PasteCurl
        | Action::OpenFolder
        | Action::LogIn
        | Action::LocalTorrent
        | Action::Play
        | Action::Open
        | Action::Reveal
        | Action::OpenSourcePage => None,
    }
}

pub fn task(task: &Task, lang: solen_app::Language) -> Value {
    let kind = match &task.spec.kind {
        Kind::Pending(_) => "pending",
        Kind::Hls(_) => "hls",
        Kind::FlvLive(_) => "flv-live",
        Kind::File(_) => "file",
        Kind::Torrent(_) => "torrent",
        Kind::Cloud(_) => "cloud",
        Kind::Web(_) => "web",
    };
    let live_options = match &task.spec.kind {
        Kind::Hls(hls) if hls.live => Some(live_record_options(hls.live_options)),
        Kind::FlvLive(flv) => Some(live_record_options(solen_app::LiveRecordOptions {
            start: solen_app::LiveStartMode::LiveEdge,
            max_duration_secs: flv.max_duration_secs,
        })),
        _ => None,
    };
    json!({
        "id": task.id.0,
        "kind": kind,
        "title": task.spec.title,
        "url": task.spec.url.as_str(),
        "headers": task.spec.headers,
        "sourcePage": task.spec.openable_source_page().map(|url| url.as_str()),
        "sourceBrowser": task.spec.source_browser.map(solen_app::BrowserKind::code),
        "expired": solen_app::is_expired_download(task),
        "status": status(&task.status, lang),
        "outputs": task.spec.outputs(),
        "createdAt": task.created_at,
        "finishedAt": task.finished_at,
        "active": millis(task.active),
        "segments": task.total,
        "writeOnly": task.write_only,
        "audioOnly": task.spec.hls().is_some_and(|hls| hls.audio_only),
        "clip": task.spec.hls().and_then(|hls| hls.clip).map(|clip| json!({
            "startMs": clip.start_ms(),
            "endMs": clip.end_ms(),
        })),
        "live": task.spec.is_live(),
        "liveOptions": live_options,
        "flvSegments": task.flv_segments,
        "seeding": task.seeding,
        "torrentSequential": task.spec.torrent().map(|t| t.sequential),
        "torrentPrioritizeFirstLast": task.spec.torrent().map(|t| t.prioritize_first_last),
        "queuePos": task.queue_pos,
        "speedLimit": task.speed_limit,
        "proxy": match task.proxy.0 {
            None => "inherit",
            Some(Proxy::Direct) => "direct",
            Some(Proxy::System) => "system",
            Some(Proxy::Url(_)) => "custom",
        },
        "overwrite": task.overwrite,
        "renamedFrom": task.renamed_from,
        "pluginAccount": task.plugin_account,
        "webSavedBytes": task.web_saved_bytes,
        "checksums": {
            "sha256": task.checksums.sha256,
            "md5": task.checksums.md5,
        },
        "expectedChecksum": task.expected_checksum,
        "scheduledAt": task.scheduled_at,
        "batchId": task.batch_id.map(|b| b.0),
        "result": task.result.as_ref().map(|result| json!({
            "duration": result.duration.map(millis),
            "bytes": result.bytes,
            "resolution": result.resolution,
            "media": result.media,
        })),
    })
}

fn status(status: &Status, lang: solen_app::Language) -> Value {
    match status {
        Status::Preparing => json!({ "kind": "preparing" }),
        Status::Waiting(ask) => json!({ "kind": "waiting", "for": ask.code() }),
        Status::Running => json!({ "kind": "running" }),
        Status::Queued => json!({ "kind": "queued" }),
        Status::Paused => json!({ "kind": "paused" }),
        Status::Failed(failure) => json!({
            "kind": "failed",
            "reason": failure.kind.code(),
            "parameters": match failure.kind {
                solen_app::FailureKind::Status(status) => json!({"status":status}),
                solen_app::FailureKind::WebCookies(Some(reason)) => json!({"cause":reason}),
                solen_app::FailureKind::WebCookiesDenied => json!({"cause":"denied"}),
                _ => json!({}),
            },
            "retryHelps": failure.kind.retry_helps(),
            "text": failure.text(lang),
        }),
        Status::Done => json!({ "kind": "done" }),
        Status::DiscardUnfinished => json!({ "kind": "discard-unfinished" }),
    }
}

fn stage(stage: &Stage) -> Value {
    match stage {
        Stage::Working(step) => json!({ "kind": "working", "step": self::step(step) }),
        Stage::Asking(offer) => json!({ "kind": "asking", "offer": self::offer(offer) }),
    }
}

fn step(step: &Step) -> Value {
    match step {
        Step::Identifying => json!({ "kind": "identifying" }),
        Step::Resolving { plugin } => json!({ "kind": "resolving", "plugin": plugin }),
        Step::Installing {
            plugin,
            name,
            name_i18n,
            progress,
        } => {
            json!({
                "kind": "installing",
                "plugin": plugin,
                "name": name,
                "name_i18n": name_i18n,
                "progress": install(*progress),
            })
        }
        Step::Metadata(progress) => json!({
            "kind": "metadata",
            "peers": progress.peers,
            "problem": progress
                .tracker_error
                .as_ref()
                .or(progress.public_trackers_error.as_ref())
                .or(progress.proxy_problem.as_ref()),
        }),
        Step::PageQueued { ahead, away } => {
            json!({ "kind": "page-queued", "ahead": ahead, "away": away })
        }
        Step::Page { found } => json!({ "kind": "page", "found": found }),
        Step::Probing => json!({ "kind": "probing" }),
        Step::Starting => json!({ "kind": "starting" }),
    }
}

fn install_stage(stage: InstallStage) -> &'static str {
    match stage {
        InstallStage::Preparing => "preparing",
        InstallStage::Runtime => "runtime",
        InstallStage::Package => "package",
        InstallStage::Dependencies => "dependencies",
        InstallStage::Setup => "setup",
        InstallStage::Checking => "checking",
    }
}

fn install(progress: InstallProgress) -> Value {
    json!({
        "stage": install_stage(progress.stage),
        "bytes": progress.bytes,
        "total": progress.total,
    })
}

/// 停下等用户时的可选项；`kind` 与 `tasks.choose` 的 `answer` 怎么对应见 README.md。
fn offer(offer: &Offer) -> Value {
    match offer {
        Offer::Quality(probe) => json!({
            "kind": "quality",
            "hls": self::probe(probe),
        }),
        Offer::WebQuality(resolved) => json!({
            "kind": "web-quality",
            "title": resolved.media.title,
            "duration": resolved
                .media
                .duration
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                .map(millis),
            "choices": resolved.choices.iter().map(choice).collect::<Vec<_>>(),
            "preferred": resolved.preferred,
            "subtitles": resolved
                .media
                .subtitles
                .iter()
                .enumerate()
                .map(|(index, sub)| {
                    json!({
                        "index": index,
                        "language": sub.language,
                        "name": sub.name,
                        "auto": sub.auto,
                        "ext": sub.ext,
                    })
                })
                .collect::<Vec<_>>(),
        }),
        Offer::Files { info, pikpak } => json!({
            "kind": "files",
            "torrent": torrent(info),
            "offload": pikpak,
        }),
        Offer::Confirm(recognized) => {
            let mut value = json!({ "kind": "confirm" });
            match recognized {
                Recognized::Paired { bytes } => {
                    value["file"] = json!({"paired":true,"length":bytes,"contentType":"video/mp4"})
                }
                Recognized::File(file) => {
                    value["file"] = json!({
                        "name": file.file_name,
                        "length": file.length,
                        "contentType": file.content_type,
                    });
                }
                Recognized::Hls(probe) => value["hls"] = self::probe(probe),
                Recognized::FlvLive(probed) => {
                    value["flvLive"] = json!({
                        "url": probed.final_url.as_str(),
                        "contentType": probed.content_type,
                        "hasVideo": probed.has_video,
                        "hasAudio": probed.has_audio,
                        "title": probed.title,
                    });
                }
                Recognized::Torrent(info) => value["torrent"] = torrent(info),
            }
            value
        }
        Offer::Components(offer) => {
            let (state, reason) = match &offer.state {
                OfferState::Missing => ("missing", None),
                OfferState::Failed(reason) => ("failed", Some(reason.as_str())),
                OfferState::Broken(reason) => ("broken", Some(reason.as_str())),
            };
            json!({
                "kind": "components",
                "id": offer.id,
                "name": offer.name,
                "name_i18n": offer.name_i18n,
                "version": offer.version,
                "repository": offer.repository,
                "permissions": offer.permissions,
                "isolation": isolation(offer.isolation),
                "follow": offer.follow,
                "size": offer.size,
                "state": state,
                "reason": reason,
            })
        }
        Offer::Streams(options) => json!({ "kind": "streams", "streams": streams(options) }),
        Offer::Page(ask) => json!({ "kind": "page", "for": solen_app::Ask::Page(*ask).code() }),
        Offer::Browsing(options) => json!({ "kind": "browsing", "streams": streams(options) }),
        Offer::Duplicate(offer) => json!({
            "kind": "duplicate",
            "folder": offer.folder,
            "name": offer.name,
            "suggested": offer.suggested,
            "canOverwrite": offer.can_overwrite,
        }),
        Offer::AccountRequired(offer) => {
            let reason = match offer.reason {
                solen_app::plugin::AccountReason::Missing => "missing",
                solen_app::plugin::AccountReason::Expired => "expired",
                solen_app::plugin::AccountReason::Forbidden => "forbidden",
            };
            let target = match &offer.target {
                solen_app::AccountWaitTarget::AnyAccount => json!({ "kind": "any-account" }),
                solen_app::AccountWaitTarget::Specific(account_id) => {
                    json!({ "kind": "specific", "accountId": account_id })
                }
                solen_app::AccountWaitTarget::OtherAccount(rejected) => {
                    json!({ "kind": "other-account", "rejected": rejected })
                }
            };
            json!({
                "kind": "account-required",
                "plugin": offer.plugin,
                "name": offer.name,
                "name_i18n": offer.name_i18n,
                "version": offer.version,
                "reason": reason,
                "target": target,
                "message": offer.message,
                "notice": offer.notice,
            })
        }
    }
}

fn streams(options: &[StreamOption]) -> Vec<Value> {
    options
        .iter()
        .map(|option| {
            let (source, plugin) = match &option.source {
                StreamSource::Browser | StreamSource::PrivateExpired => ("browser", None),
                StreamSource::Page => ("page", None),
                StreamSource::Plugin(id) => ("plugin", Some(id)),
                StreamSource::PluginSearch(_) => ("plugin", None),
            };
            let display = |url: &hs_m3u8_core::Url| {
                format!("{}{}", url.origin().ascii_serialization(), url.path())
            };
            let mut web = Value::Null;
            let (kind, hls, file, reason) = match &option.probed {
                Ok(StreamMedia::Web(resolved)) => {
                    web = json!({
                        "title": resolved.media.title,
                        "choices": resolved.choices.iter().map(choice).collect::<Vec<_>>(),
                        "preferred": resolved.preferred,
                    });
                    (Some("web"), None, None, None)
                }
                Ok(StreamMedia::Hls(found)) => (Some("hls"), Some(probe(found)), None, None),
                Ok(StreamMedia::File(info)) => (
                    Some("file"),
                    None,
                    Some(json!({
                        "url": display(&info.url),
                        "name": info.file_name,
                        "length": info.length,
                        "acceptsRanges": info.accepts_ranges,
                        "contentType": info.content_type,
                    })),
                    None,
                ),
                Err(_) if option.source == StreamSource::PrivateExpired => {
                    (None, None, None, Some("private-expired"))
                }
                Err(_) => (None, None, None, Some("unavailable")),
            };
            json!({
                "previous": option.previous,
                "pairedAudio":option.paired_audio,
                "tracks":option.tracks().map(|t|json!({"video":t.video,"audio":t.audio,"duration":t.duration_ms,"single":t.single})),
                "url": display(&option.url),
                "source": source,
                "plugin": plugin,
                "web": web,
                "label": option.label,
                "kind": kind,
                "hls": hls,
                "file": file,
                "reason": reason,
            })
        })
        .collect()
}

fn probe(probe: &Probe) -> Value {
    let (variants, audio, subtitles) =
        probe
            .master
            .as_ref()
            .map_or_else(Default::default, |master| {
                (
                master
                    .variants
                    .iter()
                    .map(|variant| {
                        json!({
                            "index": variant.index,
                            "name": variant.name,
                            "roles": variant.roles,
                            "bandwidth": variant.bandwidth,
                            "resolution": variant.resolution.map(|size| (size.width, size.height)),
                            "codecs": variant.codecs,
                            "audioGroup": variant.audio_group,
                            "subtitleGroup": variant.subtitle_group,
                            "frameRate": variant.frame_rate,
                            "videoRange": variant.video_range,
                        })
                    })
                    .collect::<Vec<_>>(),
                master
                    .audio
                    .iter()
                    .map(|audio| {
                        json!({
                            "index": audio.index,
                            "group": audio.group,
                            "name": audio.name,
                            "language": audio.language,
                            "default": audio.default,
                            "channels": audio.channels,
                            "codecs": audio.codecs,
                            "roles": audio.roles,
                            "bandwidth": audio.bandwidth,
                            "alternate": audio.alternate,
                            "separate": audio.separate,
                        })
                    })
                    .collect::<Vec<_>>(),
                master
                    .subtitles
                    .iter()
                    .map(|sub| {
                        let (supported, reason) = match &sub.support {
                            solen_app::SubtitleSupport::Supported => (true, None),
                            solen_app::SubtitleSupport::NotRead => (false, None),
                            solen_app::SubtitleSupport::Unsupported(fmt) => {
                                (false, Some(fmt.to_string()))
                            }
                            solen_app::SubtitleSupport::Unreadable(prob) => {
                                (false, Some(prob.to_string()))
                            }
                        };
                        json!({
                            "index": sub.index,
                            "group": sub.group,
                            "name": sub.name,
                            "language": sub.language,
                            "default": sub.default,
                            "autoselect": sub.autoselect,
                            "forced": sub.forced,
                            "codecs": sub.codecs,
                            "roles": sub.roles,
                            "bandwidth": sub.bandwidth,
                            "supported": supported,
                            "unsupportedReason": reason,
                        })
                    })
                    .collect::<Vec<_>>(),
            )
            });
    let selected_variant = probe
        .master
        .as_ref()
        .map(|master| master.selected.variant.index);
    let selected_audio: Vec<usize> = probe
        .master
        .as_ref()
        .map(|master| master.selected.audio.iter().map(|a| a.index).collect())
        .unwrap_or_default();
    let selected_subtitles: Vec<usize> = probe
        .master
        .as_ref()
        .map(|master| master.selected.subtitles.iter().map(|s| s.index).collect())
        .unwrap_or_default();
    json!({
        "live": probe.live,
        "duration": probe.tracks.first().map(|track| millis(track.duration)),
        "windowDurationMs": probe.live.then(|| probe.tracks.first().map(|track| millis(track.duration))).flatten(),
        "selectedVariant": selected_variant,
        "selectedAudio": selected_audio,
        "selectedSubtitles": selected_subtitles,
        "variants": variants,
        "audio": audio,
        "subtitles": subtitles,
    })
}

fn choice(choice: &Choice) -> Value {
    let video = choice.video_codec.as_ref().map(|codec| match codec {
        VideoCodec::H264 => "h264",
        VideoCodec::Hevc => "hevc",
        VideoCodec::Vp9 => "vp9",
        VideoCodec::Av1 => "av1",
        VideoCodec::Other(name) => name,
        VideoCodec::Unknown => "unknown",
    });
    let audio = choice.audio_codec.as_ref().map(|codec| match codec {
        AudioCodec::Aac => "aac",
        AudioCodec::Opus => "opus",
        AudioCodec::Mp3 => "mp3",
        AudioCodec::Ac3 => "ac3",
        AudioCodec::Eac3 => "eac3",
        AudioCodec::Flac => "flac",
        AudioCodec::Alac => "alac",
        AudioCodec::Vorbis => "vorbis",
        AudioCodec::Other(name) => name,
        AudioCodec::Unknown => "unknown",
    });
    let allowed_containers: Vec<&'static str> = choice
        .allowed_containers()
        .into_iter()
        .map(|c| match c {
            solen_app::web::Container::Original => "original",
            solen_app::web::Container::Mp4 => "mp4",
            solen_app::web::Container::Matroska => "mkv",
        })
        .collect();
    json!({
        "width": choice.width,
        "height": choice.height,
        "fps": choice.fps,
        "video": video,
        "audio": audio,
        "dynamicRange": choice.dynamic_range,
        "extension": choice.ext,
        "allowedContainers": allowed_containers,
        "mp4IncompatibleReason": choice.mp4_incompatible_reason(),
        "size": choice.size.map(|size| size.bytes),
    })
}

fn torrent(info: &TorrentInfo) -> Value {
    json!({
        "name": info.name,
        "files": info
            .files
            .iter()
            .map(|file| json!({ "index": file.index, "path": file.path, "size": file.size }))
            .collect::<Vec<_>>(),
    })
}

pub fn settings(settings: &Settings) -> Value {
    json!({
        "folder": settings.folder,
        "proxy": match &settings.proxy {
            Proxy::System => "system",
            Proxy::Direct => "direct",
            Proxy::Url(url) => url.as_str(),
        },
        "language": settings.language.map_or("system", solen_app::Language::tag),
        "effectiveLanguage": settings.language.unwrap_or_else(solen_app::Language::system).tag(),
        "theme": match settings.theme {
            Theme::Eclipse => "eclipse",
            Theme::BloodMoon => "blood-moon",
        },
        "seeding": match settings.seeding {
            Seeding::Off => json!({ "kind": "off" }),
            Seeding::Until { ratio_percent, minutes } => json!({
                "kind": "until",
                "ratioPercent": ratio_percent,
                "minutes": minutes,
            }),
        },
        "uploadLimit": settings.upload_limit,
        "torrentProxy": settings.torrent_proxy.as_ref().map(|url| url.as_str()),
        "torrentPort": settings.torrent_port,
        "dhtBootstrapNodes": settings.dht_bootstrap_nodes,
        "checkUpdates": settings.check_updates,
        "updateMode": settings.update_mode.code(),
        "webPreference": match settings.web_preference {
            Preference::Compatible => "compatible",
            Preference::Quality => "quality",
        },
        "maxHeight": settings.max_height,
        "confirmBeforeStart": settings.confirm_before_start,
        "webPages": settings.web_pages,
        "maxConcurrent": settings.max_concurrent,
        "downloadLimit": settings.download_limit,
        "categorize": settings.categorize,
        "categories": settings
            .categories
            .iter()
            .map(|(cat, rule)| {
                (
                    cat.code().to_owned(),
                    json!({
                        "extensions": rule.extensions,
                        "folder": rule.folder,
                    }),
                )
            })
            .collect::<serde_json::Map<String, Value>>(),
        "onDuplicate": settings.on_duplicate.code(),
        "checksum": settings.checksum.code(),
        "clipboardMonitor": settings.clipboard_monitor,
        "systemNotifications": settings.system_notifications,
        "browser": json!({
            "autoTakeover": settings.browser.auto_takeover,
            "minSizeBytes": settings.browser.min_size_bytes,
            "extensions": settings.browser.extensions,
            "excludedSites": settings.browser.excluded_sites,
        }),
        "schedule": settings.schedule,
        "aria2Enabled": settings.aria2_enabled,
        "aria2Port": settings.aria2_port,
        "mcpEnabled": settings.mcp_enabled,
        "mcpPort": settings.mcp_port,
        "mcpAllowQuery": settings.mcp_allow_query,
        "mcpAllowSearch": settings.mcp_allow_search,
        "mcpAllowCreate": settings.mcp_allow_create,
        "mcpAllowLan": settings.mcp_allow_lan,
        "mcpStorageGrants": settings.mcp_storage_grants,
        "streamPlayer": settings.stream_player.code(),
        "requiredAudioLanguages": settings.required_audio_languages,
        "requiredSubtitleLanguages": settings.required_subtitle_languages,
    })
}

pub fn browser_statuses(
    statuses: &[solen_app::BrowserStatus],
    authorized_memory_sites: &[String],
) -> Value {
    json!({
        "minExtensionVersion": solen_app::MIN_EXTENSION_VERSION,
        "authorizedMemorySites": authorized_memory_sites,
        "browsers": statuses.iter().map(|s| {
            let registration = match &s.registration {
                solen_app::BrowserRegistration::Registered => json!({ "state": "registered" }),
                solen_app::BrowserRegistration::NotRegistered(issue) => {
                    let (code, detail) = match issue {
                        solen_app::RegistrationIssue::MissingManifest => ("missing-manifest", None),
                        solen_app::RegistrationIssue::PathMismatch => ("path-mismatch", None),
                        solen_app::RegistrationIssue::InvalidManifest => ("invalid-manifest", None),
                        solen_app::RegistrationIssue::Io(msg) => ("io", Some(msg.as_str())),
                    };
                    json!({ "state": "not-registered", "reason": code, "detail": detail })
                }
            };
            json!({
                "browser": s.browser.code(),
                "name": s.browser.display_name(),
                "installed": s.installed,
                "connected": s.is_connected(),
                "siteCookies": s.supports_site_cookies(),
                "versionOutdated": s.version_outdated,
                "registration": registration,
                "connection": s.connection.as_ref().map(|c| json!({
                    "version": c.version,
                    "lastSeen": c.last_seen,
                    "protocolVersion": c.protocol_version,
                    "siteCookies": c.site_cookies,
                })),
            })
        }).collect::<Vec<_>>(),
    })
}

fn check_level(level: solen_app::CheckLevel) -> &'static str {
    match level {
        solen_app::CheckLevel::Ok => "ok",
        solen_app::CheckLevel::Warn => "warn",
        solen_app::CheckLevel::Bad => "bad",
    }
}

pub fn checks(checks: &[solen_app::Check], lang: solen_app::Language) -> Value {
    use solen_app::CheckItem as I;
    json!({
        "checks": checks
            .iter()
            .map(|check| {
                let item = match check.item {
                    I::Listen => "listen",
                    I::PortMapping => "port-mapping",
                    I::Incoming => "incoming",
                    I::Dht => "dht",
                    I::Trackers => "trackers",
                    I::PublicTrackers => "public-trackers",
                    I::Swarm => "swarm",
                    I::Upload => "upload",
                };
                json!({
                    "item": item,
                    "level": check_level(check.level),
                    "text": check.text.get(lang),
                })
            })
            .collect::<Vec<_>>()
    })
}

pub fn torrent_files(files: &[solen_app::TorrentFile]) -> Value {
    json!({
        "files": files
            .iter()
            .map(|file| {
                json!({
                    "index": file.index,
                    "path": file.path,
                    "size": file.size,
                    "done": file.done,
                    "wanted": file.wanted,
                    "sharesPreviousPiece": file.shares_previous_piece,
                })
            })
            .collect::<Vec<_>>()
    })
}

pub fn network_report(report: &solen_app::NetworkReport, lang: solen_app::Language) -> Value {
    use solen_app::NetItem as I;
    json!({
        "checks": report
            .checks
            .iter()
            .map(|check| {
                let item = match check.item {
                    I::Dht => "dht",
                    I::UdpTrackers => "udp-trackers",
                    I::Ipv6 => "ipv6",
                    I::Proxy => "proxy",
                    I::Incoming => "incoming",
                };
                json!({
                    "item": item,
                    "level": check_level(check.level),
                    "text": check.text.get(lang),
                })
            })
            .collect::<Vec<_>>(),
        "verdict": report.verdict.get(lang),
    })
}

/// 一个事件对应的通知。
pub enum Notice {
    /// 任务的进度：没发出的可以换成更新的
    Progress(TaskId, Value),
    Plain {
        /// 说的是哪个任务
        task: Option<TaskId>,
        method: &'static str,
        params: Value,
    },
    /// 别的通知已说明的
    Nothing,
}

pub fn event(event: &Event, lang: solen_app::Language) -> Notice {
    let plain = |task: Option<TaskId>, method, params| Notice::Plain {
        task,
        method,
        params,
    };
    let note = |id: Option<TaskId>, text: String| {
        let task = id.map(|id| id.0);
        plain(id, "notice", json!({ "task": task, "text": text }))
    };
    let progress =
        |id: &TaskId, value| Notice::Progress(*id, json!({ "id": id.0, "progress": value }));
    match event {
        Event::Added { task } => plain(
            Some(task.id),
            "task.added",
            json!({ "task": self::task(task, lang) }),
        ),
        Event::Changed { task } => plain(
            Some(task.id),
            "task.changed",
            json!({ "task": self::task(task, lang) }),
        ),
        Event::Stage { id, stage } => plain(
            Some(*id),
            "task.stage",
            json!({ "id": id.0, "stage": stage.as_deref().map(self::stage) }),
        ),
        Event::Removed { id } => plain(Some(*id), "task.removed", json!({ "id": id.0 })),
        Event::Progress { id, progress: now } => progress(id, hls_progress(now)),
        Event::FlvLiveProgress { id, progress: now } => progress(id, flv_live_progress(now)),
        Event::FileProgress { id, progress: now } => progress(id, file_progress(now)),
        Event::TorrentProgress { id, progress: now } => progress(id, torrent_progress(now)),
        Event::CloudProgress { id, progress: now } => progress(id, cloud_progress(now)),
        Event::WebProgress { id, progress: now } => progress(id, web_progress(now)),
        Event::ChecksumProgress { id, done, total } => progress(
            id,
            json!({ "kind": "checksum", "done": done, "total": total }),
        ),
        Event::ChecksumFailed { id, reason } => {
            note(Some(*id), format!("完成后校验失败：{reason}"))
        }
        Event::SpeedLimitUnavailable { reason } => note(
            None,
            format!("读取下载限速设置失败，保留当前限速：{reason}"),
        ),
        // 做种开始与停下随 task.changed 报出
        Event::SeedingStarted { .. } => Notice::Nothing,
        // 结果随 tasks.act 的答复与 task.removed、task.changed 报出
        Event::Discarding { .. } | Event::Discarded { .. } => Notice::Nothing,
        Event::SeedingNotSaved { id, reason } => note(
            Some(*id),
            format!("做种的进度未能保存，将再次尝试：{reason}"),
        ),
        Event::SeedingEnded { id, end, unsaved } => {
            let why = match end {
                SeedEnd::Reached | SeedEnd::Stopped => None,
                SeedEnd::Incomplete => Some("下载的文件不完整，已停止做种".to_owned()),
                SeedEnd::Failed(reason) => Some(format!("做种出错：{reason}")),
            };
            let unsaved = unsaved
                .as_ref()
                .map(|reason| format!("做种的状态未能保存：{reason}"));
            let texts: Vec<String> = why.into_iter().chain(unsaved).collect();
            if texts.is_empty() {
                Notice::Nothing
            } else {
                note(Some(*id), texts.join("；"))
            }
        }
        Event::Ended {
            id,
            status,
            leftovers,
            unsaved,
            ..
        } => plain(
            Some(*id),
            "task.ended",
            json!({
                "id": id.0,
                "status": self::status(status, lang),
                "leftovers": leftovers.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "unsaved": unsaved,
            }),
        ),
        Event::MediaWarning { id, warning } => note(Some(*id), warning.text(lang)),
        Event::TotalUnsaved { id, error } => {
            note(Some(*id), format!("任务的分片数未能保存：{error}"))
        }
        Event::Orphaned { paths, reason } => {
            let paths: Vec<String> = paths
                .iter()
                .map(|path| path.display().to_string())
                .collect();
            note(
                None,
                format!(
                    "任务未能建立（{reason}），以下内容需要手动处理：{}",
                    paths.join("、")
                ),
            )
        }
        Event::SettingsChanged => plain(None, "settings.changed", json!({})),
        Event::Plugin { id } => plain(None, "plugin.changed", json!({ "id": id })),
        Event::PluginReposChanged => plain(None, "plugin.reposChanged", json!({})),
        Event::BrowserChanged => plain(None, "browser.changed", json!({})),
        Event::ToolboxChanged(job) => plain(None, "toolbox.changed", json!({ "job": job })),
        Event::TranscodeChanged(job) => plain(None, "transcode.changed", json!({ "job": job })),
        Event::TranscodeConfigChanged(config) => {
            plain(None, "transcode.configChanged", json!({ "config": config }))
        }
        Event::LiveReservationChanged(reservation) => plain(
            None,
            "liveReservation.changed",
            json!({ "reservation": reservation }),
        ),
        Event::LiveReservationProbing { id, probing } => plain(
            None,
            "liveReservation.probing",
            json!({ "id": id, "probing": probing }),
        ),
        Event::LiveReservationRemoved { id } => {
            plain(None, "liveReservation.removed", json!({ "id": id }))
        }
        Event::PostprocessChanged(job) => plain(None, "postprocess.changed", json!({ "job": job })),
        Event::PostprocessPresetsChanged => plain(None, "postprocess.presetsChanged", json!({})),
        Event::BrowserHandoffFailed { browser, reason } => note(
            None,
            format!("{} 交来的下载没能建任务：{reason}", browser.display_name()),
        ),
        Event::ExtensionCookieState { id, state } => {
            let payload = match state {
                solen_app::ExtensionCookieState::Requested { request_id, site } => json!({
                    "id": id.0,
                    "status": "requested",
                    "requestId": request_id,
                    "site": site,
                }),
                solen_app::ExtensionCookieState::AwaitingApproval { request_id, site } => json!({
                    "id": id.0,
                    "status": "awaiting-approval",
                    "requestId": request_id,
                    "site": site,
                }),
                solen_app::ExtensionCookieState::Applied { site, count } => json!({
                    "id": id.0,
                    "status": "applied",
                    "site": site,
                    "count": count,
                }),
                solen_app::ExtensionCookieState::Empty { site } => json!({
                    "id": id.0,
                    "status": "empty",
                    "site": site,
                }),
                solen_app::ExtensionCookieState::Denied { site, reason } => json!({
                    "id": id.0,
                    "status": "denied",
                    "site": site,
                    "reason": reason,
                }),
            };
            plain(Some(*id), "browser.extensionCookies", payload)
        }
        Event::PluginExtensionCookieState { plugin_id, state } => {
            let payload = match state {
                solen_app::ExtensionCookieState::Requested { request_id, site } => json!({
                    "pluginId": plugin_id,
                    "status": "requested",
                    "requestId": request_id,
                    "site": site,
                }),
                solen_app::ExtensionCookieState::AwaitingApproval { request_id, site } => json!({
                    "pluginId": plugin_id,
                    "status": "awaiting-approval",
                    "requestId": request_id,
                    "site": site,
                }),
                solen_app::ExtensionCookieState::Applied { site, count } => json!({
                    "pluginId": plugin_id,
                    "status": "applied",
                    "site": site,
                    "count": count,
                }),
                solen_app::ExtensionCookieState::Empty { site } => json!({
                    "pluginId": plugin_id,
                    "status": "empty",
                    "site": site,
                }),
                solen_app::ExtensionCookieState::Denied { site, reason } => json!({
                    "pluginId": plugin_id,
                    "status": "denied",
                    "site": site,
                    "reason": reason,
                }),
            };
            plain(None, "plugin.extensionCookies", payload)
        }
        Event::BatchAdded {
            batch,
            replaced_task,
        } => {
            let mut payload = json!({ "batch": self::batch(batch) });
            if let Some(id) = replaced_task {
                payload["replacedTaskId"] = json!(id.0);
            }
            plain(None, "batch.added", payload)
        }
        Event::BatchChanged { batch } => plain(
            None,
            "batch.changed",
            json!({ "batch": self::batch(batch) }),
        ),
        Event::BatchRemoved { id } => plain(None, "batch.removed", json!({ "id": id.0 })),
        Event::SourceReplaced { id } => {
            plain(Some(*id), "task.sourceReplaced", json!({ "id": id.0 }))
        }
        Event::SourceUnconfirmed { id, unconfirmed } => plain(
            Some(*id),
            "task.sourceUnconfirmed",
            json!({
                "id": id.0,
                "unconfirmedSource": unconfirmed.as_ref().map(|u| unconfirmed_source(u, lang)),
            }),
        ),
        Event::WeakResumeVerified { id } => {
            plain(Some(*id), "task.weakResumeVerified", json!({ "id": id.0 }))
        }
        Event::ScheduleChanged => plain(None, "schedule.changed", json!({})),
        Event::AfterQueueChanged { state } => plain(
            None,
            "schedule.afterQueueChanged",
            json!({ "afterQueue": state }),
        ),
        Event::AfterQueueTriggered { action } => plain(
            None,
            "schedule.afterQueueTriggered",
            json!({ "action": action }),
        ),
        Event::VideoStateChanged => plain(None, "video.stateChanged", json!({})),
    }
}

pub fn batch(batch: &solen_app::Batch) -> Value {
    let phase = match batch.phase {
        solen_app::BatchPhase::Previewing => "previewing",
        solen_app::BatchPhase::Active => "active",
    };
    let web_pref = match batch.preferences.web_preference {
        Preference::Compatible => "compatible",
        Preference::Quality => "quality",
    };
    json!({
        "id": batch.id.0,
        "title": batch.title,
        "source": batch_source(&batch.source),
        "phase": phase,
        "originalCount": batch.original_count,
        "mergedDuplicateCount": batch.merged_duplicate_count(),
        "showsVideoPreferences": batch.shows_video_preferences(),
        "previewFirstFileName": solen_app::preview_first_file_name(batch),
        "createdAt": batch.created_at,
        "startedAt": batch.started_at,
        "preferences": {
            "maxHeight": batch.preferences.max_height,
            "webPreference": web_pref,
            "audioOnly": batch.preferences.audio_only,
            "folder": batch.preferences.folder,
            "autoCategorize": batch.preferences.auto_categorize,
            "namingTemplate": batch.preferences.naming_template,
        },
        "items": batch.items.iter().map(batch_item).collect::<Vec<_>>(),
    })
}

fn batch_source(source: &solen_app::BatchSource) -> Value {
    match source {
        solen_app::BatchSource::Paste => json!({ "kind": "paste" }),
        solen_app::BatchSource::TextFile { name } => json!({
            "kind": "text-file",
            "name": name,
        }),
        solen_app::BatchSource::Torrents => json!({ "kind": "torrents" }),
        solen_app::BatchSource::Plugin {
            plugin_id,
            source_name,
            account_id,
            source_browser,
            source_page,
        } => {
            let mut obj = json!({
                "kind": "plugin",
                "pluginId": plugin_id,
                "sourceName": source_name,
                "accountId": account_id,
            });
            if let Some(browser) = source_browser {
                obj["sourceBrowser"] = json!(browser.code());
            }
            if let Some(page) = source_page {
                obj["sourcePage"] = json!(page);
            }
            obj
        }
        solen_app::BatchSource::Extension {
            browser,
            page_title,
            page_url,
        } => json!({
            "kind": "extension",
            "browser": browser.map(solen_app::BrowserKind::code),
            "pageTitle": page_title,
            "pageUrl": page_url,
        }),
    }
}

fn batch_media_kind(kind: solen_app::BatchMediaKind) -> &'static str {
    match kind {
        solen_app::BatchMediaKind::Unknown => "unknown",
        solen_app::BatchMediaKind::File => "file",
        solen_app::BatchMediaKind::Hls => "hls",
        solen_app::BatchMediaKind::Dash => "dash",
        solen_app::BatchMediaKind::WebVideo => "web-video",
        solen_app::BatchMediaKind::WebPage => "web-page",
        solen_app::BatchMediaKind::Torrent => "torrent",
        solen_app::BatchMediaKind::Cloud => "cloud",
    }
}

fn batch_merged_basis(basis: solen_app::MergedBasis) -> &'static str {
    match basis {
        solen_app::MergedBasis::InfoHash => "info-hash",
        solen_app::MergedBasis::MediaId => "media-id",
        solen_app::MergedBasis::StrongEtag => "strong-etag",
        solen_app::MergedBasis::Request => "request",
    }
}

fn batch_probe_state(state: &solen_app::BatchProbeState) -> Value {
    match state {
        solen_app::BatchProbeState::Probing => json!({ "state": "probing" }),
        solen_app::BatchProbeState::Ready => json!({ "state": "ready" }),
        solen_app::BatchProbeState::NeedsAttention { attention } => {
            let att = match attention {
                solen_app::BatchAttention::LoginRequired {
                    plugin_id,
                    plugin_name,
                } => json!({
                    "kind": "login-required",
                    "pluginId": plugin_id,
                    "pluginName": plugin_name,
                }),
                solen_app::BatchAttention::PluginMissing {
                    plugin_id,
                    plugin_name,
                } => json!({
                    "kind": "plugin-missing",
                    "pluginId": plugin_id,
                    "pluginName": plugin_name,
                }),
                solen_app::BatchAttention::AuthOrChallenge { status, detail } => json!({
                    "kind": "auth-or-challenge",
                    "status": status,
                    "detail": detail,
                }),
                solen_app::BatchAttention::Transient { detail } => json!({
                    "kind": "transient",
                    "detail": detail,
                }),
            };
            json!({
                "state": "needs-attention",
                "attention": att,
            })
        }
        solen_app::BatchProbeState::Unusable { reason } => {
            let r = match reason {
                solen_app::BatchUnusable::Drm => json!({ "kind": "drm" }),
                solen_app::BatchUnusable::InvalidLink { detail } => json!({
                    "kind": "invalid-link",
                    "detail": detail,
                }),
                solen_app::BatchUnusable::DeadLink { status, detail } => json!({
                    "kind": "dead-link",
                    "status": status,
                    "detail": detail,
                }),
                solen_app::BatchUnusable::Unsupported { detail } => json!({
                    "kind": "unsupported",
                    "detail": detail,
                }),
            };
            json!({
                "state": "unusable",
                "reason": r,
            })
        }
    }
}

fn batch_content_id(cid: &solen_app::RawContentId) -> Value {
    match cid {
        solen_app::RawContentId::Torrent { info_hash } => json!({
            "kind": "torrent",
            "infoHash": info_hash,
        }),
        solen_app::RawContentId::Media {
            extractor,
            video_id,
        } => json!({
            "kind": "media",
            "extractor": extractor,
            "videoId": video_id,
        }),
        solen_app::RawContentId::StrongEtag { origin, etag } => json!({
            "kind": "strong-etag",
            "origin": origin,
            "etag": etag,
        }),
    }
}

fn batch_meta(meta: &solen_app::BatchProbeMeta) -> Value {
    json!({
        "title": meta.title,
        "extension": meta.extension,
        "size": meta.size,
        "exactSize": meta.exact_size,
        "duration": meta.duration_secs.map(|s| s.saturating_mul(1000)),
        "resolution": meta.resolution,
        "live": meta.live,
        "contentId": meta.content_id.as_ref().map(batch_content_id),
        "selectedVideoKey": meta.selected_video_key,
        "hasVideo": meta.has_video,
    })
}

fn batch_duplicate(dup: &solen_app::BatchDuplicate) -> Value {
    match dup {
        solen_app::BatchDuplicate::None => json!({ "kind": "none" }),
        solen_app::BatchDuplicate::ExistingTask {
            task_id,
            torrent_locked,
        } => json!({
            "kind": "existing-task",
            "taskId": task_id.0,
            "torrentLocked": torrent_locked,
        }),
        solen_app::BatchDuplicate::Suspected { basis } => {
            let b = match basis {
                solen_app::SuspectedBasis::SameNameAndSizeInBatch { ordinal } => json!({
                    "kind": "same-name-and-size-in-batch",
                    "ordinal": ordinal,
                }),
                solen_app::SuspectedBasis::SameNameAndSizeInList { task_id } => json!({
                    "kind": "same-name-and-size-in-list",
                    "taskId": task_id.0,
                }),
            };
            json!({
                "kind": "suspected",
                "basis": b,
            })
        }
    }
}

fn batch_overrides(ov: &solen_app::BatchItemOverride) -> Value {
    let max_height = match ov.max_height {
        None => json!("inherit"),
        Some(None) => Value::Null,
        Some(Some(h)) => json!(h.get()),
    };
    json!({
        "maxHeight": max_height,
        "audioOnly": ov.audio_only,
        "customName": ov.custom_name,
        "subfolder": ov.subfolder,
    })
}

pub fn batch_rule(rule: &solen_app::BatchRule) -> Value {
    let max_height = match rule.max_height {
        None => json!("inherit"),
        Some(None) => Value::Null,
        Some(Some(h)) => json!(h.get()),
    };
    json!({
        "id": rule.id.0,
        "name": rule.name,
        "host": rule.host,
        "mediaKind": rule.media_kind.map(batch_media_kind),
        "extension": rule.extension,
        "maxHeight": max_height,
        "webPreference": rule.web_preference.map(|pref| match pref {
            Preference::Compatible => "compatible",
            Preference::Quality => "quality",
        }),
        "audioOnly": rule.audio_only,
        "subfolder": rule.subfolder,
        "autoCategorize": rule.auto_categorize,
        "namingTemplate": rule.naming_template,
    })
}

pub fn batch_submission_preview(preview: &solen_app::BatchSubmissionPreview) -> Value {
    let items: Vec<Value> = preview
        .items
        .iter()
        .map(|entry| {
            let excluded_reason = entry.excluded_reason.as_ref().map(|r| match r {
                solen_app::BatchExcludeReason::Unusable => json!({ "kind": "unusable" }),
                solen_app::BatchExcludeReason::TorrentLocked { task_id } => {
                    json!({ "kind": "torrent-locked", "taskId": task_id.0 })
                }
                solen_app::BatchExcludeReason::DuplicateExisting { task_id } => {
                    json!({ "kind": "duplicate-existing", "taskId": task_id.0 })
                }
                solen_app::BatchExcludeReason::Unchecked => json!({ "kind": "unchecked" }),
            });
            let conflict = entry.conflict.as_ref().map(|c| match c {
                solen_app::BatchPathConflict::InBatch { first_item_id } => {
                    json!({ "kind": "in-batch", "firstItemId": first_item_id.0 })
                }
                solen_app::BatchPathConflict::OnDisk => json!({ "kind": "on-disk" }),
            });
            json!({
                "itemId": entry.item_id.0,
                "included": entry.included,
                "excludedReason": excluded_reason,
                "matchedRuleId": entry.matched_rule_id.map(|id| id.0),
                "matchedRuleName": entry.matched_rule_name,
                "finalPath": entry.final_path,
                "conflict": conflict,
            })
        })
        .collect();
    json!({
        "includedCount": preview.included_count,
        "excludedCount": preview.excluded_count,
        "conflictCount": preview.conflict_count,
        "items": items,
    })
}

fn batch_item(item: &solen_app::BatchItem) -> Value {
    json!({
        "id": item.id.0,
        "ordinal": item.ordinal,
        "title": item.display_title(),
        "rawText": item.raw_text,
        "mergedLines": item.merged_lines,
        "mergedBasis": item.merged_basis.map(batch_merged_basis),
        "url": item.url.as_ref().map(|u| u.as_str()),
        "headers": item.headers,
        "checked": item.checked,
        "canCheck": item.can_check(),
        "mediaKind": batch_media_kind(item.media_kind),
        "probeState": batch_probe_state(&item.probe_state),
        "meta": batch_meta(&item.meta),
        "duplicate": batch_duplicate(&item.duplicate),
        "overrides": batch_overrides(&item.overrides),
        "hasOverrides": !item.overrides.is_empty(),
        "taskId": item.task_id.map(|t| t.0),
    })
}

fn job_stage(stage: JobStage) -> &'static str {
    match stage {
        JobStage::Preparing => "preparing",
        JobStage::Downloading => "downloading",
        JobStage::Recording => "recording",
        JobStage::Writing => "writing",
        JobStage::Done => "done",
    }
}

fn segments(count: SegmentCounts) -> Value {
    json!({
        "done": count.done,
        "total": count.total,
        "failed": count.failed,
        "expired": count.expired,
        "gap": count.gap,
    })
}

fn live_record_options(opts: solen_app::LiveRecordOptions) -> Value {
    let (start, from_end_secs) = match opts.start {
        solen_app::LiveStartMode::LiveEdge => ("live-edge", None),
        solen_app::LiveStartMode::WindowStart => ("window-start", None),
        solen_app::LiveStartMode::FromEnd { secs } => ("from-end", Some(secs)),
    };
    json!({
        "start": start,
        "fromEndSecs": from_end_secs,
        "maxDurationSecs": opts.max_duration_secs,
    })
}

fn flv_live_progress(progress: &solen_app::FlvLiveProgress) -> Value {
    let stage = match progress.stage {
        solen_app::FlvLiveStage::Connecting => "connecting",
        solen_app::FlvLiveStage::Recording => "recording",
        solen_app::FlvLiveStage::Reconnecting => "reconnecting",
        solen_app::FlvLiveStage::Finalizing => "finalizing",
    };
    json!({
        "kind": "flv-live",
        "stage": stage,
        "duration": millis(progress.duration),
        "bytes": progress.bytes,
        "currentSegment": progress.current_segment,
        "completedSegments": progress.completed_segments,
        "reconnectAttempts": progress.reconnect_attempts,
        "interruptions": progress.interruptions,
        "lastError": progress.last_error,
        "maxDuration": progress.max_duration.map(millis),
    })
}

fn hls_progress(progress: &Progress) -> Value {
    let tracks: Vec<_> = progress
        .tracks
        .iter()
        .map(|track| {
            json!({
                "kind": match track.kind {
                    TrackKind::Video => "video",
                    TrackKind::Audio => "audio",
                    TrackKind::Subtitles => "subtitles",
                },
                "segments": segments(track.segments),
                "bytes": track.bytes,
                "unrecordedTail": track.unrecorded_tail,
            })
        })
        .collect();
    json!({
        "kind": "hls",
        "stage": job_stage(progress.stage),
        "segments": segments(progress.segments),
        "tracks": tracks,
        "refreshErrors": progress.refresh_errors.iter().map(|error| error.as_ref().map(ToString::to_string)).collect::<Vec<_>>(),
        "mergeUnsupported": progress.merge_unsupported.as_ref().map(ToString::to_string),
        "duration": millis(progress.duration),
        "bytes": progress.bytes,
        "received": progress.received,
    })
}

fn file_progress(progress: &FileProgress) -> Value {
    json!({
        "kind": "file",
        "stage": job_stage(progress.stage),
        "bytes": progress.bytes,
        "total": progress.total,
        "received": progress.received,
        "connections": progress.connections,
    })
}

fn torrent_progress(progress: &TorrentProgress) -> Value {
    json!({
        "kind": "torrent",
        "stage": match progress.phase {
            TorrentPhase::Checking { .. } => "checking",
            TorrentPhase::Downloading => "downloading",
            TorrentPhase::Finishing => "finishing",
            TorrentPhase::Seeding => "seeding",
        },
        "bytes": progress.done,
        "total": progress.wanted,
        "received": progress.received,
        "uploaded": progress.uploaded,
        "downloadRate": progress.download_rate,
        "uploadRate": progress.upload_rate,
        "peers": progress.peers,
        "seeds": progress.seeds,
    })
}

fn cloud_progress(progress: &CloudProgress) -> Value {
    match progress {
        CloudProgress::Remote { phase, percent } => json!({
            "kind": "cloud",
            "stage": match phase {
                CloudPhase::Queued => "remote-queued",
                CloudPhase::Running => "remote-running",
                CloudPhase::Paused => "remote-paused",
            },
            "percent": percent,
        }),
        CloudProgress::Listing => json!({ "kind": "cloud", "stage": "listing" }),
        CloudProgress::Fetching {
            index,
            count,
            done,
            total,
            received,
            file,
        } => json!({
            "kind": "cloud",
            "stage": "downloading",
            "file": index,
            "files": count,
            "bytes": done + file.bytes,
            "total": total,
            "received": received,
        }),
        CloudProgress::Skipped { index, output } => json!({
            "kind": "cloud",
            "stage": "skipped",
            "file": index,
            "output": output,
        }),
        CloudProgress::Verifying {
            index,
            count,
            done,
            total,
            checked,
        } => json!({
            "kind": "cloud",
            "stage": "verifying",
            "file": index,
            "files": count,
            "bytes": done,
            "total": total,
            "checked": checked,
        }),
    }
}

fn web_progress(progress: &WebProgress) -> Value {
    match progress {
        WebProgress::Resolving => json!({ "kind": "web", "stage": "resolving" }),
        WebProgress::Waiting { until } => {
            json!({ "kind": "web", "stage": "waiting", "until": until })
        }
        WebProgress::Fetching {
            part,
            parts,
            bytes,
            total,
            received,
        } => json!({
            "kind": "web",
            "stage": "downloading",
            "file": part,
            "files": parts,
            "bytes": bytes,
            "total": total,
            "received": received,
        }),
        WebProgress::Merging { written, total } => json!({
            "kind": "web",
            "stage": "merging",
            "bytes": written,
            "total": total,
        }),
    }
}

fn isolation(iso: Isolation) -> Value {
    use solen_app::plugin::{SandboxUnsupportedReason as Reason, UnisolatedReason};
    let detail = match iso {
        Isolation::Isolated(backend) => json!({"backend": backend.to_string()}),
        Isolation::Unisolated(UnisolatedReason::BrowserCookiesPermission) => {
            json!({"reason":"browser-cookies"})
        }
        Isolation::Unisolated(UnisolatedReason::Platform(reason)) => match reason {
            Reason::OtherPlatform => json!({"reason":"unsupported-platform"}),
            Reason::MissingSymbol(symbol) => json!({"reason":"missing-symbol","symbol":symbol}),
            Reason::MissingHelper(path) => json!({"reason":"missing-helper","path":path}),
            Reason::KernelUnsupported => json!({"reason":"kernel-unsupported"}),
            Reason::KernelDisabled => json!({"reason":"kernel-disabled"}),
            Reason::WindowsTokenUnavailable => json!({"reason":"token-unavailable"}),
            Reason::FilesystemLacksAcls => json!({"reason":"filesystem-lacks-acls"}),
        },
    };
    json!({
        "detail": detail,
        "isolated": iso.is_isolated(),
        "text": iso.to_string(),
    })
}

fn plugin_source(source: &PluginSource) -> Value {
    match source {
        PluginSource::Repo {
            repository,
            channel,
        } => json!({
            "kind": "repo",
            "repository": repository,
            "channel": channel,
        }),
        PluginSource::GitHub {
            repository,
            tag,
            path,
        } => json!({
            "kind": "github",
            "repository": repository,
            "tag": tag,
            "path": path,
        }),
        PluginSource::Local { dir } => json!({
            "kind": "local",
            "dir": dir,
        }),
    }
}

fn plugin_state(state: &PluginState) -> Value {
    match state {
        PluginState::Pending => json!({ "kind": "pending" }),
        PluginState::Installing(progress) => {
            json!({ "kind": "installing", "progress": install(*progress) })
        }
        PluginState::Ready => json!({ "kind": "ready" }),
        PluginState::Updating(progress) => {
            json!({ "kind": "updating", "progress": install(*progress) })
        }
        PluginState::Failed(reason) => json!({ "kind": "failed", "reason": reason }),
        PluginState::UpdateFailed(reason) => json!({ "kind": "update-failed", "reason": reason }),
        PluginState::Broken(reason) => json!({ "kind": "broken", "reason": reason }),
    }
}

fn setting_value(item: &SettingValue) -> Value {
    let mut value = match &item.def.kind {
        SettingKind::String { default } => json!({
            "type": "string",
            "default": default,
        }),
        SettingKind::Secret => json!({
            "type": "secret",
        }),
        SettingKind::Bool { default } => json!({
            "type": "bool",
            "default": default,
        }),
        SettingKind::Enum { options, default } => json!({
            "type": "enum",
            "default": default,
            "options": options,
        }),
        SettingKind::Choice { default } => json!({
            "type": "choice",
            "default": default,
        }),
    };
    value["key"] = json!(item.def.key);
    value["title"] = json!(item.def.title);
    value["title_i18n"] = json!(item.def.title_i18n);
    value["value"] = item.value.clone();
    value
}

fn available_update(available: &Available) -> Value {
    json!({
        "version": available.version,
        "confirm": available.confirm,
        "skipped": available.skipped,
    })
}

pub fn plugin_info(info: &PluginInfo) -> Value {
    let ui_entries: Vec<Value> = info
        .ui_entries
        .iter()
        .map(|entry| {
            json!({
                "key": entry.key,
                "op": match entry.op {
                    solen_app::plugin::UiEntryOp::Browse => "browse",
                },
                "label": entry.label,
                "label_i18n": entry.label_i18n,
                "requires_account": entry.requires_account,
            })
        })
        .collect();
    let accounts: Vec<Value> = info
        .accounts
        .iter()
        .map(|acc| {
            json!({
                "accountId": acc.account_id,
                "name": acc.name,
                "handle": acc.handle,
                "detail": acc.detail,
                "detail_i18n": acc.detail_i18n,
                "isDefault": acc.is_default,
                "state": acc.state.code(),
                "loggedInAt": acc.logged_in_at,
            })
        })
        .collect();
    json!({
        "id": info.id,
        "name": info.name,
        "version": info.version,
        "protocol": info.protocol,
        "name_i18n": info.name_i18n,
        "description": info.description,
        "description_i18n": info.description_i18n,
        "source": info.source.as_ref().map(plugin_source),
        "commit": info.commit,
        "enabled": info.enabled,
        "autoUpdate": info.auto_update,
        "previous": info.previous,
        "state": plugin_state(&info.state),
        "isolation": info.isolation.map(isolation),
        "ops": info.ops,
        "permissions": info.permissions,
        "uiEntries": ui_entries,
        "provides": info.provides,
        "accounts": accounts,
        "settings": info.settings.iter().map(setting_value).collect::<Vec<_>>(),
        "update": info.update.as_ref().map(available_update),
    })
}

pub fn site_choice(site: &SiteChoice) -> Value {
    json!({
        "host": site.host,
        "chosen": site.chosen,
        "plugins": site.plugins,
    })
}

fn host_overlap(overlap: &HostOverlap) -> Value {
    json!({
        "host": overlap.pattern.as_pattern_str(),
        "plugins": overlap.plugins,
    })
}

pub fn inspection(info: &Inspection) -> Value {
    json!({
        "id": info.id,
        "name": info.name,
        "version": info.version,
        "name_i18n": info.name_i18n,
        "author": info.author,
        "description": info.description,
        "description_i18n": info.description_i18n,
        "source": plugin_source(&info.source),
        "commit": info.commit,
        "ops": info.ops,
        "permissions": info.permissions,
        "follow": info.follow,
        "isolation": isolation(info.isolation),
        "dependencies": info.dependencies.map(|(count, size)| json!({ "count": count, "size": size })),
        "overlaps": info.overlaps.iter().map(host_overlap).collect::<Vec<_>>(),
        "installed": info.installed,
    })
}

fn release(rel: &Release, host: &HostCompat) -> Value {
    let wheels: serde_json::Map<String, Value> = rel
        .wheels
        .iter()
        .map(|(target, w)| (target.clone(), json!({ "count": w.count, "size": w.size })))
        .collect();
    let compat = rel.check_compat(host);
    json!({
        "version": rel.version,
        "packageVersion": rel.package_version,
        "prerelease": rel.prerelease,
        "commit": rel.commit,
        "url": rel.url.as_str(),
        "size": rel.size,
        "sha256": rel.sha256,
        "wheels": wheels,
        "updatedAt": rel.updated_at,
        "protocol": rel.protocol,
        "minSolenVersion": rel.min_solen_version,
        "uiVersion": rel.ui_version,
        "ops": rel.raw_ops,
        "runtimes": rel.raw_runtimes,
        "permissions": rel.raw_permissions,
        "follow": rel.follow,
        "hasSettings": rel.has_settings,
        "readmeUrl": rel.readme_url,
        "compatible": compat.is_ok(),
        "incompatibleReason": compat.err(),
    })
}

fn listing(item: &Listing, host: &HostCompat) -> Value {
    // 保持控制协议 v1 向后兼容：`channels.<渠道>` 仍为当前宿主选中的兼容版单个对象（无兼容版时省略）；
    // 新增 `channelReleases.<渠道>` 返回该渠道按新到旧排列的全部候选版本及兼容标记。
    let mut channels = serde_json::Map::new();
    let mut channel_releases = serde_json::Map::new();
    for (ch, list) in &item.channels {
        if let Ok(selected) = item.select_release(ch, host) {
            channels.insert(ch.clone(), release(selected, host));
        }
        let items: Vec<Value> = list.iter().map(|rel| release(rel, host)).collect();
        channel_releases.insert(ch.clone(), Value::Array(items));
    }
    let history: Vec<Value> = item
        .history
        .iter()
        .map(|h| {
            json!({
                "version": h.version,
                "channel": h.channel,
                "publishedAt": h.published_at,
                "summary": h.summary,
                "summary_i18n": h.summary_i18n,
            })
        })
        .collect();
    json!({
        "id": item.id,
        "name": item.name,
        "name_i18n": item.name_i18n,
        "author": item.author,
        "description": item.description,
        "description_i18n": item.description_i18n,
        "ops": item.ops,
        "runtimes": item.runtimes,
        "permissions": item.permissions,
        "follow": item.follow,
        "hasSettings": item.has_settings,
        "defaultChannel": item.default_channel,
        "readmeUrl": item.readme_url,
        "channels": channels,
        "channelReleases": channel_releases,
        "history": history,
    })
}

pub fn plugin_index(index: &Index, host: &HostCompat) -> Value {
    json!({
        "version": index.version,
        "repository": index.repository,
        "generatedAt": index.generated_at,
        "plugins": index.plugins.iter().map(|item| listing(item, host)).collect::<Vec<_>>(),
    })
}

pub fn plugin_repo(repo: &PluginRepo) -> Value {
    json!({
        "repository": repo.repository,
        "builtin": repo.builtin,
        "addedAt": repo.added_at,
    })
}

pub fn repo_index(entry: &RepoIndex, host: &HostCompat) -> Value {
    let (index, error) = match &entry.result {
        Ok(idx) => (Some(plugin_index(idx, host)), None),
        Err(reason) => (None, Some(reason.as_str())),
    };
    json!({
        "repository": entry.repo.repository,
        "builtin": entry.repo.builtin,
        "addedAt": entry.repo.added_at,
        "index": index,
        "error": error,
    })
}

pub fn option_items(items: &[OptionItem]) -> Value {
    json!({ "options": items })
}

pub fn workspace_capabilities(cap: solen_app::WorkspaceCapabilities) -> Value {
    json!({
        "hasVideo": cap.has_video,
        "hasPlaces": cap.has_places,
        "hasSearch": cap.has_search,
        "showSectionSwitcher": cap.show_section_switcher,
    })
}

pub fn pinned_place(place: &solen_app::PinnedPlace) -> Value {
    json!({
        "id": place.id,
        "pluginId": place.plugin_id,
        "accountId": place.account_id,
        "targetKind": place.target_kind.code(),
        "root": place.root,
        "pathOrTarget": place.path_or_target,
        "title": place.title,
        "subtitle": place.subtitle,
        "iconKind": place.icon_kind.code(),
        "sortOrder": place.sort_order,
        "createdAt": place.created_at,
    })
}

pub fn recent_place(place: &solen_app::RecentPlace) -> Value {
    json!({
        "id": place.id,
        "pluginId": place.plugin_id,
        "targetKind": place.target_kind.code(),
        "root": place.root,
        "pathOrTarget": place.path_or_target,
        "title": place.title,
        "subtitle": place.subtitle,
        "iconKind": place.icon_kind.code(),
        "openedAt": place.opened_at,
    })
}

pub fn places_sidebar(sidebar: &solen_app::PlacesSidebar) -> Value {
    let pinned: Vec<Value> = sidebar.pinned.iter().map(pinned_place).collect();
    let recent: Vec<Value> = sidebar.recent.iter().map(recent_place).collect();
    let accounts: Vec<Value> = sidebar
        .accounts
        .iter()
        .map(|row| {
            let lists: Vec<Value> = row
                .generic_lists
                .iter()
                .map(|l| {
                    json!({
                        "id": l.id,
                        "title": l.title,
                        "title_i18n": l.title_i18n,
                        "requiresAccount": l.requires_account,
                    })
                })
                .collect();
            json!({
                "pluginId": row.plugin_id,
                "pluginName": row.plugin_name,
                "pluginName_i18n": row.plugin_name_i18n,
                "accountId": row.account_id,
                "accountName": row.account_name,
                "accountHandle": row.account_handle,
                "accountState": row.account_state.map(solen_app::PluginAccountState::code),
                "hasStorage": row.has_storage,
                "genericLists": lists,
            })
        })
        .collect();
    json!({
        "pinned": pinned,
        "accounts": accounts,
        "recent": recent,
    })
}

pub fn paste_resolution(res: &solen_app::PasteResolution) -> Value {
    match res {
        solen_app::PasteResolution::PlainUrl { url } => json!({
            "kind": "plain",
            "url": url,
        }),
        solen_app::PasteResolution::Drm { url, plugin_id } => json!({
            "kind": "drm",
            "url": url,
            "pluginId": plugin_id,
        }),
        solen_app::PasteResolution::Ambiguous {
            url,
            candidates,
            allow_plain_download,
        } => {
            let items: Vec<Value> = candidates
                .iter()
                .map(|c| {
                    json!({
                        "pluginId": c.plugin_id,
                        "pluginName": c.plugin_name,
                        "pluginName_i18n": c.plugin_name_i18n,
                        "protocol": c.protocol,
                        "hasProvides": c.has_provides,
                    })
                })
                .collect();
            json!({
                "kind": "ambiguous",
                "url": url,
                "candidates": items,
                "allowPlainDownload": allow_plain_download,
            })
        }
        solen_app::PasteResolution::DirectDownload {
            url,
            plugin_id,
            account_id,
            item,
        } => {
            let (safe_headers, secret_headers) =
                solen_app::browser::split_sensitive_headers(&item.headers);
            json!({
                "kind": "direct-download",
                "url": url,
                "pluginId": plugin_id,
                "accountId": account_id,
                "item": {
                    "id": item.id,
                    "title": item.title,
                    "url": item.url,
                    "headers": safe_headers,
                    "hasSensitiveHeaders": !secret_headers.is_empty(),
                    "size": item.size,
                    "duration": item.duration,
                    "expected_checksum": item.expected_checksum,
                },
            })
        }
        solen_app::PasteResolution::DownloadBatch {
            url,
            plugin_id,
            account_id,
            items,
        } => {
            let safe_items: Vec<Value> = items
                .iter()
                .map(|item| {
                    let (safe_headers, secret_headers) =
                        solen_app::browser::split_sensitive_headers(&item.headers);
                    json!({
                        "id": item.id,
                        "title": item.title,
                        "url": item.url,
                        "headers": safe_headers,
                        "hasSensitiveHeaders": !secret_headers.is_empty(),
                        "size": item.size,
                        "duration": item.duration,
                        "expected_checksum": item.expected_checksum,
                    })
                })
                .collect();
            json!({
                "kind": "download-batch",
                "url": url,
                "pluginId": plugin_id,
                "accountId": account_id,
                "items": safe_items,
            })
        }
        solen_app::PasteResolution::OpenContainer {
            url,
            plugin_id,
            account_id,
            container,
            preview,
        } => {
            let preview_val = match preview.as_ref() {
                solen_app::ContainerPreview::Storage(out) => json!({
                    "kind": "storage",
                    "entries": out.entries,
                    "next": out.next,
                }),
                solen_app::ContainerPreview::Generic(page) => json!({
                    "kind": "generic",
                    "page": generic_page(page),
                }),
                solen_app::ContainerPreview::Video(v) => json!({
                    "kind": "video",
                    "video": v,
                }),
                solen_app::ContainerPreview::Error {
                    message,
                    account_required,
                } => json!({
                    "kind": "error",
                    "message": message,
                    "accountRequired": account_required,
                }),
            };
            json!({
                "kind": "open-container",
                "url": url,
                "pluginId": plugin_id,
                "accountId": account_id,
                "container": container,
                "preview": preview_val,
            })
        }
        solen_app::PasteResolution::LegacyPlugin { url, plugin_id } => json!({
            "kind": "legacy-plugin",
            "url": url,
            "pluginId": plugin_id,
        }),
    }
}

/// 序列化协议第 3 版通用列表 / 搜索页，剥离所有 `open.kind == "download"` 条目中的敏感鉴权头。
pub fn generic_page(page: &solen_app::plugin::GenericPage) -> Value {
    let mut sanitized = page.clone();
    let mut sensitive_flags: Vec<Vec<Option<bool>>> = Vec::with_capacity(sanitized.sections.len());
    for section in &mut sanitized.sections {
        let mut row_flags = Vec::with_capacity(section.items.len());
        for item in &mut section.items {
            let flag = match &mut item.open {
                solen_app::plugin::GenericItemOpen::Download { headers, .. } => {
                    let pairs: Vec<(String, String)> = headers
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    let (safe, secret) = solen_app::browser::split_sensitive_headers(&pairs);
                    headers.clear();
                    for (k, v) in safe {
                        headers.insert(k, v);
                    }
                    Some(!secret.is_empty())
                }
                _ => None,
            };
            row_flags.push(flag);
        }
        sensitive_flags.push(row_flags);
    }
    let mut val = serde_json::to_value(&sanitized).unwrap_or_else(|_| json!({}));
    if let Some(sections) = val.get_mut("sections").and_then(Value::as_array_mut) {
        for (sec_val, flags) in sections.iter_mut().zip(sensitive_flags) {
            if let Some(items) = sec_val.get_mut("items").and_then(Value::as_array_mut) {
                for (item_val, flag) in items.iter_mut().zip(flags) {
                    if let (Some(has_secret), Some(open_obj)) = (
                        flag,
                        item_val.get_mut("open").and_then(Value::as_object_mut),
                    ) {
                        open_obj.insert("hasSensitiveHeaders".to_owned(), Value::Bool(has_secret));
                    }
                }
            }
        }
    }
    val
}

pub fn bulk_summary(summary: &solen_app::BulkDownloadSummary) -> Value {
    json!({
        "planId": summary.plan_id,
        "sourceTitle": summary.source_title,
        "fileCount": summary.file_count,
        "totalBytes": summary.total_bytes,
        "hasUnknownSizes": summary.has_unknown_sizes,
        "truncatedByLimit": summary.truncated_by_limit,
    })
}

pub fn bulk_result(res: &solen_app::BulkDownloadResult) -> Value {
    let ids: Vec<i64> = res.task_ids.iter().map(|t| t.0).collect();
    json!({
        "planId": res.plan_id,
        "taskIds": ids,
        "enqueuedCount": res.enqueued_count,
        "cancelled": res.cancelled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_plugin_source_and_entry_metadata_wire_shape() {
        let b = solen_app::Batch {
            id: solen_app::BatchId(7),
            title: "雪线频道".to_owned(),
            source: solen_app::BatchSource::Plugin {
                plugin_id: "browse-hub".to_owned(),
                source_name: "浏览频道中心".to_owned(),
                account_id: Some("u-alpha".to_owned()),
                source_browser: None,
                source_page: None,
            },
            phase: solen_app::BatchPhase::Previewing,
            preferences: solen_app::BatchPreferences {
                max_height: None,
                web_preference: Preference::Quality,
                audio_only: false,
                folder: std::path::PathBuf::from(if cfg!(windows) { r"C:\dl" } else { "/dl" }),
                auto_categorize: true,
                naming_template: String::new(),
            },
            explicit_prefs: solen_app::BatchPreferenceMask::default(),
            proxy: solen_app::TaskProxy::default(),
            original_count: 1,
            created_at: 100,
            started_at: None,
            items: vec![solen_app::BatchItem {
                id: solen_app::BatchItemId(11),
                batch_id: solen_app::BatchId(7),
                ordinal: 0,
                raw_text: "https://hub.test/v/1".to_owned(),
                merged_lines: vec!["https://hub.test/v/1".to_owned()],
                merged_basis: None,
                url: Some(hs_m3u8_core::Url::parse("https://hub.test/v/1").unwrap()),
                headers: Vec::new(),
                checked: true,
                user_toggled: false,
                media_kind: solen_app::BatchMediaKind::WebVideo,
                probe_state: solen_app::BatchProbeState::Ready,
                meta: solen_app::BatchProbeMeta {
                    title: Some("雪线之上".to_owned()),
                    extension: Some("mp4".to_owned()),
                    size: Some(536_870_912),
                    exact_size: true,
                    duration_secs: Some(841),
                    resolution: Some((1920, 1080)),
                    live: false,
                    content_id: None,
                    selected_video_key: None,
                    has_video: true,
                    expected_checksum: None,
                },
                duplicate: solen_app::BatchDuplicate::None,
                overrides: solen_app::BatchItemOverride::default(),
                task_id: None,
            }],
        };
        let encoded = batch(&b);
        assert_eq!(encoded["source"]["kind"], "plugin");
        assert_eq!(encoded["source"]["pluginId"], "browse-hub");
        assert_eq!(encoded["source"]["sourceName"], "浏览频道中心");
        assert_eq!(encoded["source"]["accountId"], "u-alpha");
        assert_eq!(encoded["items"][0]["meta"]["size"], 536_870_912u64);
        assert_eq!(encoded["items"][0]["meta"]["exactSize"], true);
        assert_eq!(encoded["items"][0]["meta"]["duration"], 841_000u64);
    }

    #[test]
    fn batch_added_event_and_plugin_source_carry_replaced_task_and_origin() {
        let b = solen_app::Batch {
            id: solen_app::BatchId(9),
            title: "solen-app/solen".to_owned(),
            source: solen_app::BatchSource::Plugin {
                plugin_id: "github".to_owned(),
                source_name: "GitHub".to_owned(),
                account_id: Some("u1".to_owned()),
                source_browser: Some(solen_app::BrowserKind::Chrome),
                source_page: Some("https://github.com/solen-app/solen".to_owned()),
            },
            phase: solen_app::BatchPhase::Previewing,
            preferences: solen_app::BatchPreferences {
                max_height: None,
                web_preference: Preference::Quality,
                audio_only: false,
                folder: std::path::PathBuf::from(if cfg!(windows) { r"C:\dl" } else { "/dl" }),
                auto_categorize: true,
                naming_template: String::new(),
            },
            explicit_prefs: solen_app::BatchPreferenceMask::default(),
            proxy: solen_app::TaskProxy(Some(hs_m3u8_core::Proxy::Url(
                hs_m3u8_core::Url::parse("http://user:secret@127.0.0.1:7890").unwrap(),
            ))),
            original_count: 2,
            created_at: 200,
            started_at: None,
            items: Vec::new(),
        };
        let Notice::Plain { method, params, .. } = event(
            &Event::BatchAdded {
                batch: Box::new(b),
                replaced_task: Some(solen_app::TaskId(42)),
            },
            solen_app::Language::Hans,
        ) else {
            panic!("BatchAdded 应编码为 Plain 通知");
        };
        let text = params.to_string();
        assert!(!text.contains("secret"), "控制事件严禁泄露代理口令");
        assert_eq!(method, "batch.added");
        assert_eq!(params["replacedTaskId"], 42);
        assert_eq!(params["batch"]["source"]["sourceBrowser"], "chrome");
        assert_eq!(
            params["batch"]["source"]["sourcePage"],
            "https://github.com/solen-app/solen"
        );
    }

    #[test]
    fn windows_and_cross_platform_isolation_wire_shapes_match_protocol_doc() {
        use solen_app::plugin::{
            SandboxBackend, SandboxUnsupportedReason as Reason, UnisolatedReason,
        };

        let win_iso = isolation(Isolation::Isolated(SandboxBackend::WindowsRestrictedToken));
        assert_eq!(win_iso["isolated"], true);
        assert_eq!(
            win_iso["detail"]["backend"],
            "Windows Restricted Token + Job Object"
        );
        assert_eq!(win_iso["text"], "隔离 · 只能联网");

        let no_tok = isolation(Isolation::Unisolated(UnisolatedReason::Platform(
            Reason::WindowsTokenUnavailable,
        )));
        assert_eq!(no_tok["isolated"], false);
        assert_eq!(no_tok["detail"]["reason"], "token-unavailable");

        let no_acl = isolation(Isolation::Unisolated(UnisolatedReason::Platform(
            Reason::FilesystemLacksAcls,
        )));
        assert_eq!(no_acl["isolated"], false);
        assert_eq!(no_acl["detail"]["reason"], "filesystem-lacks-acls");
    }
}
