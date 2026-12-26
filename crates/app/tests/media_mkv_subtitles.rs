//! 统一成品格式（MP4 / MKV / 原格式本地 HLS）、单音轨 `.srt` 基础字幕、完成明细与零网络重下改存 MKV 端到端测试。

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use hs_m3u8_core::Url;
use solen_app::{
    Answer, Event, Offer, OutputKind, OutputSpec, Service, Setting, Status, Store,
    SubtitleDelivery, SubtitleOutcome, TaskId, TrackOutcome, track_preference_with_subtitle,
};
use tempfile::TempDir;
use tokio::sync::mpsc;

fn open_service(store: &Path) -> (Service, mpsc::UnboundedReceiver<Event>) {
    Service::new(
        Store::open(store).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        solen_app::TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        solen_app::PluginConfig::without_plugins(std::env::temp_dir().join("solen-no-plugins")),
    )
    .unwrap()
}

fn fixture_ts_segment() -> Vec<u8> {
    std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/ts_a/seg0.ts"),
    )
    .expect("读取测试 TS 分片")
}

#[derive(Clone)]
struct MediaServerState {
    seg: Arc<Vec<u8>>,
    seg_hits: Arc<AtomicUsize>,
    live: bool,
}

async fn start_media_server(live: bool) -> (Url, Arc<AtomicUsize>) {
    let state = MediaServerState {
        seg: Arc::new(fixture_ts_segment()),
        seg_hits: Arc::new(AtomicUsize::new(0)),
        live,
    };
    let hits = state.seg_hits.clone();
    let app = Router::new()
        .route(
            "/master.m3u8",
            get(|| async {
                let body = concat!(
                    "#EXTM3U\n",
                    "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"中文\",LANGUAGE=\"zh\",DEFAULT=YES,URI=\"sub.m3u8\"\n",
                    "#EXT-X-STREAM-INF:BANDWIDTH=1200000,RESOLUTION=320x240,SUBTITLES=\"subs\"\n",
                    "video.m3u8\n",
                );
                ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], body)
            }),
        )
        .route(
            "/video.m3u8",
            get(|State(st): State<MediaServerState>| async move {
                let body = if st.live {
                    concat!(
                        "#EXTM3U\n",
                        "#EXT-X-VERSION:3\n",
                        "#EXT-X-TARGETDURATION:4\n",
                        "#EXT-X-MEDIA-SEQUENCE:0\n",
                        "#EXTINF:2.0,\n",
                        "seg0.ts\n",
                    )
                } else {
                    concat!(
                        "#EXTM3U\n",
                        "#EXT-X-VERSION:3\n",
                        "#EXT-X-TARGETDURATION:4\n",
                        "#EXT-X-MEDIA-SEQUENCE:0\n",
                        "#EXTINF:2.0,\n",
                        "seg0.ts\n",
                        "#EXT-X-ENDLIST\n",
                    )
                };
                ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], body)
            }),
        )
        .route(
            "/sub.m3u8",
            get(|| async {
                let body = concat!(
                    "#EXTM3U\n",
                    "#EXT-X-VERSION:3\n",
                    "#EXT-X-TARGETDURATION:4\n",
                    "#EXT-X-MEDIA-SEQUENCE:0\n",
                    "#EXTINF:2.0,\n",
                    "sub0.vtt\n",
                    "#EXT-X-ENDLIST\n",
                );
                ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], body)
            }),
        )
        .route(
            "/sub0.vtt",
            get(|| async {
                let body = concat!(
                    "WEBVTT\n",
                    "X-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000\n\n",
                    "00:00:00.100 --> 00:00:01.500\n",
                    "测试字幕第一行\n",
                );
                ([(header::CONTENT_TYPE, "text/vtt")], body)
            }),
        )
        .route(
            "/seg0.ts",
            get(|State(st): State<MediaServerState>| async move {
                st.seg_hits.fetch_add(1, Ordering::SeqCst);
                ([(header::CONTENT_TYPE, "video/mp2t")], st.seg.as_ref().clone()).into_response()
            }),
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (Url::parse(&format!("http://{addr}/")).unwrap(), hits)
}

async fn wait_offer(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId) -> Offer {
    loop {
        if let Event::Stage {
            id: tid,
            stage: Some(stage),
        } = events.recv().await.unwrap()
            && tid == id
            && let solen_app::Stage::Asking(offer) = *stage
        {
            return offer;
        }
    }
}

async fn wait_ended(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId) -> Status {
    loop {
        if let Event::Ended {
            id: tid, status, ..
        } = events.recv().await.unwrap()
            && tid == id
            && !matches!(status, Status::Waiting(_))
        {
            return status;
        }
    }
}

fn add_url(
    rt: &tokio::runtime::Runtime,
    service: &Service,
    url: &Url,
    out: &Path,
) -> solen_app::Task {
    let mut pasted = rt.block_on(service.paste(url.as_str(), out, 1)).unwrap();
    pasted.pop().unwrap().unwrap()
}

#[test]
fn hls_mkv_with_srt_subtitle_persists_media_summary_and_deletes_with_files() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    let db = dir.path().join("tasks.sqlite");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (base, _hits) = rt.block_on(start_media_server(false));

    let (service, mut events) = open_service(&db);
    service
        .configure(vec![Setting::ConfirmBeforeStart(true)])
        .unwrap();

    let url = base.join("master.m3u8").unwrap();
    let task = add_url(&rt, &service, &url, &out);
    let offer = rt.block_on(wait_offer(&mut events, task.id));
    let Offer::Quality(probe) = offer else {
        panic!("含字幕的播放列表应停在选画质/字幕：{offer:?}");
    };
    let sub_idx = probe
        .master
        .as_ref()
        .unwrap()
        .subtitles
        .first()
        .expect("应探测到中文 WebVTT 字幕")
        .index;
    let pref = track_preference_with_subtitle(&probe, Some(0), None, Some(sub_idx)).unwrap();
    service
        .choose(
            task.id,
            Answer::Hls {
                preference: pref,
                output: OutputKind::Matroska,
                subtitles: SubtitleDelivery::Both,
                audio_only: false,
                folder: out.clone(),
                clip: None,
                live_options: Default::default(),
            },
        )
        .unwrap();

    assert_eq!(rt.block_on(wait_ended(&mut events, task.id)), Status::Done);
    let done = service.task(task.id).unwrap();
    let mkv_path = match &done.spec.hls().unwrap().output {
        OutputSpec::Matroska(p) => p.clone(),
        other => panic!("期望 MKV 输出，实际 {other:?}"),
    };
    assert!(mkv_path.is_file(), "MKV 主文件应落盘");

    let media = done
        .result
        .unwrap()
        .media
        .expect("完成后应记录 MediaSummary");
    assert_eq!(media.container.as_deref(), Some("MKV"));
    assert!(matches!(media.video, TrackOutcome::Present { .. }));
    assert!(matches!(media.audio, TrackOutcome::Present { .. }));
    match &media.subtitle {
        SubtitleOutcome::Produced {
            embedded_codec,
            sidecar_format,
            cues,
            ..
        } => {
            assert_eq!(embedded_codec.as_deref(), Some("subrip"));
            assert_eq!(sidecar_format.as_deref(), Some("srt"));
            assert!(cues.unwrap_or(0) >= 1);
        }
        other => panic!("期望同时产出内封与外挂 srt 字幕，实际 {other:?}"),
    }
    assert_eq!(media.sidecar_files.len(), 1);
    let srt_path = media.sidecar_files[0].clone();
    assert!(srt_path.is_file(), "外挂 .srt 文件应存在");
    let srt_text = std::fs::read_to_string(&srt_path).unwrap();
    assert!(srt_text.contains("测试字幕第一行"));

    // 重启服务后 MediaSummary 与关联外挂字幕路径应完整持久保留
    service.close().unwrap();
    drop(events);
    drop(service);
    let (service2, _events2) = open_service(&db);
    let reloaded = service2.task(task.id).unwrap();
    assert_eq!(reloaded.result.unwrap().media, Some(media));

    // 「连同文件一起删除」应同时清理主 MKV 文件与关联外挂 .srt 文件
    rt.block_on(service2.delete_with_files(task.id))
        .unwrap()
        .unwrap();
    assert!(!mkv_path.exists(), "主 MKV 文件应被删除");
    assert!(!srt_path.exists(), "关联外挂 .srt 文件应同步被删除");
    assert!(service2.task(task.id).is_err(), "任务记录应已删除");
    service2.close().unwrap();
}

#[test]
fn switch_to_matroska_reuses_recorded_segments_with_zero_network_redownload() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    let db = dir.path().join("tasks.sqlite");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (base, seg_hits) = rt.block_on(start_media_server(true));

    let (service, mut events) = open_service(&db);
    service
        .configure(vec![Setting::ConfirmBeforeStart(false)])
        .unwrap();

    let url = base.join("video.m3u8").unwrap();
    let task = add_url(&rt, &service, &url, &out);

    // 等待至少录下 1 个分片后暂停
    rt.block_on(async {
        loop {
            if let Event::Progress { id, progress } = events.recv().await.unwrap()
                && id == task.id
                && progress.segments.done >= 1
            {
                break;
            }
        }
    });
    service.pause(task.id);
    assert_eq!(
        rt.block_on(wait_ended(&mut events, task.id)),
        Status::Paused
    );
    let before_work_dir = service.task(task.id).unwrap().work_dir.clone();
    let hits_before = seg_hits.load(Ordering::SeqCst);
    assert!(hits_before >= 1);

    // 改存 MKV：任务目录不变，输出路径切为 .mkv，写出已录分片时网络重下严格为 0 次
    let switched = service.switch_to_matroska(task.id).unwrap();
    assert_eq!(switched.work_dir, before_work_dir);
    let mkv_path = match &switched.spec.hls().unwrap().output {
        OutputSpec::Matroska(p) => p.clone(),
        other => panic!("切换后应为 OutputSpec::Matroska，实际 {other:?}"),
    };
    assert_eq!(mkv_path.extension().and_then(|e| e.to_str()), Some("mkv"));

    service.write_recorded(task.id).unwrap();
    assert_eq!(rt.block_on(wait_ended(&mut events, task.id)), Status::Done);
    let hits_after = seg_hits.load(Ordering::SeqCst);
    assert_eq!(
        hits_after, hits_before,
        "改存 MKV 并写出已录分片不应产生任何分片网络请求"
    );
    assert!(mkv_path.is_file());
    assert!(!mkv_path.with_extension("mp4").exists());
    let done = service.task(task.id).unwrap();
    assert_eq!(
        done.result.unwrap().media.unwrap().container.as_deref(),
        Some("MKV")
    );

    service.close().unwrap();
}

#[test]
fn local_hls_reports_unknown_tracks_honestly_and_deletes_managed_dir() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    let db = dir.path().join("tasks.sqlite");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (base, _hits) = rt.block_on(start_media_server(false));

    let (service, mut events) = open_service(&db);
    service
        .configure(vec![Setting::ConfirmBeforeStart(true)])
        .unwrap();

    let url = base.join("video.m3u8").unwrap();
    let task = add_url(&rt, &service, &url, &out);
    let _offer = rt.block_on(wait_offer(&mut events, task.id));
    service
        .choose(
            task.id,
            Answer::Hls {
                preference: Default::default(),
                output: OutputKind::Hls,
                subtitles: SubtitleDelivery::Embed,
                audio_only: false,
                folder: out.clone(),
                clip: None,
                live_options: Default::default(),
            },
        )
        .unwrap();
    assert_eq!(rt.block_on(wait_ended(&mut events, task.id)), Status::Done);

    let done = service.task(task.id).unwrap();
    let hls_dir = match &done.spec.hls().unwrap().output {
        OutputSpec::Hls(d) => d.clone(),
        other => panic!("期望本地 HLS 目录，实际 {other:?}"),
    };
    assert!(hls_dir.join("index.m3u8").is_file());
    let media = done.result.unwrap().media.unwrap();
    assert_eq!(media.container.as_deref(), Some("HLS"));
    assert_eq!(media.video, TrackOutcome::Unknown);
    assert_eq!(media.audio, TrackOutcome::Unknown);

    rt.block_on(service.delete_with_files(task.id))
        .unwrap()
        .unwrap();
    assert!(!hls_dir.exists(), "本地 HLS 目录应被安全清理");

    service.close().unwrap();
}
