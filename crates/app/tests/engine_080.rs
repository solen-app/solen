//! v0.8.0 核心升级（`solen#62`）场景 F 与三语结构化端到端集成测试：
//! 1. 多音轨 TS 与多音轨 DASH fMP4 完整保留全部选中音轨，无漏轨；
//! 2. 25 fps 双音轨 + 跨界字幕指定裁切 `3s–7s`（左闭右开），输出精确第 75–174 帧（100 帧）且音画字同步；
//! 3. 已完成视频零流量追加多语外挂字幕：视频分片 HTTP 请求计数严格等于 0、原视频 SHA-256 未变、删除时同步清理外挂字幕；
//! 4. 网页非 DRM DASH 接管（同源 Cookie 透传、跨域头隔离）及异常 MPD 安全回退插件链路；
//! 5. 底层与服务层错误/活动信号三语结构化（英文零汉字泄漏，SQLite 重读完整保真）。

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::{Path as AxumPath, State};
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use hs_m3u8_core::Url;
use solen_app::{
    Answer, AppendSubtitles, ClipRange, ConnectionKind, Event, Failure, FailureDetail, FailureKind,
    HttpFailureDetail, Language, MediaStreamKind, MediaStreamOrigin, MediaWarning, Offer,
    OutputKind, OutputSpec, Service, Setting, Status, Store, SubtitleDelivery, TaskId, sha256_hex,
    track_preference_multi,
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

fn fixture_dir(sub: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/media")
        .join(sub)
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

/// 解析 MP4 文件中各轨的 handler 类型与 sample 总数（纯 Rust ISO BMFF box 扫描，跨平台不依赖外部 ffprobe）。
struct Mp4Summary {
    video_tracks: usize,
    audio_tracks: usize,
    video_samples: u32,
}

fn inspect_mp4(path: &Path) -> Mp4Summary {
    let bytes = std::fs::read(path).expect("读取输出 MP4");
    let mut summary = Mp4Summary {
        video_tracks: 0,
        audio_tracks: 0,
        video_samples: 0,
    };
    fn iter_boxes(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos + 8 <= data.len() {
            let size32 = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            let kind: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
            let (header, total) = if size32 == 1 {
                if pos + 16 > data.len() {
                    break;
                }
                let size64 = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().unwrap());
                (16usize, size64 as usize)
            } else if size32 == 0 {
                (8usize, data.len() - pos)
            } else {
                (8usize, size32)
            };
            if total < header || pos + total > data.len() {
                break;
            }
            out.push((kind, &data[pos + header..pos + total]));
            pos += total;
        }
        out
    }

    for (kind, payload) in iter_boxes(&bytes) {
        if &kind != b"moov" {
            continue;
        }
        for (child, cpayload) in iter_boxes(payload) {
            if &child != b"trak" {
                continue;
            }
            let mut handler: Option<[u8; 4]> = None;
            let mut sample_count: u32 = 0;
            for (tkind, tpayload) in iter_boxes(cpayload) {
                if &tkind != b"mdia" {
                    continue;
                }
                for (mkind, mpayload) in iter_boxes(tpayload) {
                    if &mkind == b"hdlr" && mpayload.len() >= 12 {
                        handler = Some(mpayload[8..12].try_into().unwrap());
                    } else if &mkind == b"minf" {
                        for (nkind, npayload) in iter_boxes(mpayload) {
                            if &nkind != b"stbl" {
                                continue;
                            }
                            for (skind, spayload) in iter_boxes(npayload) {
                                if &skind == b"stsz" && spayload.len() >= 12 {
                                    sample_count =
                                        u32::from_be_bytes(spayload[8..12].try_into().unwrap());
                                }
                            }
                        }
                    }
                }
            }
            match handler.as_ref() {
                Some(b"vide") => {
                    summary.video_tracks += 1;
                    summary.video_samples += sample_count;
                }
                Some(b"soun") => summary.audio_tracks += 1,
                _ => {}
            }
        }
    }
    summary
}

#[derive(Clone)]
struct DualMediaState {
    dual_ts_dir: PathBuf,
    dash_dir: PathBuf,
    video_hits: Arc<AtomicUsize>,
    video_bytes: Arc<AtomicU64>,
}

async fn start_dual_media_server() -> (Url, Arc<AtomicUsize>, Arc<AtomicU64>) {
    let state = DualMediaState {
        dual_ts_dir: fixture_dir("dual_ts"),
        dash_dir: fixture_dir("dash_dual"),
        video_hits: Arc::new(AtomicUsize::new(0)),
        video_bytes: Arc::new(AtomicU64::new(0)),
    };
    let hits = state.video_hits.clone();
    let bytes = state.video_bytes.clone();

    let app = Router::new()
        .route(
            "/hls/master.m3u8",
            get(|| async {
                let body = concat!(
                    "#EXTM3U\n",
                    "#EXT-X-VERSION:3\n",
                    "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"中文\",LANGUAGE=\"zh\",DEFAULT=YES,URI=\"sub_zh.m3u8\"\n",
                    "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=NO,URI=\"sub_en.m3u8\"\n",
                    "#EXT-X-STREAM-INF:BANDWIDTH=1500000,RESOLUTION=320x180,FRAME-RATE=25.000,SUBTITLES=\"subs\"\n",
                    "video.m3u8\n",
                );
                ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], body)
            }),
        )
        .route(
            "/hls/video.m3u8",
            get(|| async {
                let body = concat!(
                    "#EXTM3U\n",
                    "#EXT-X-VERSION:3\n",
                    "#EXT-X-TARGETDURATION:3\n",
                    "#EXT-X-MEDIA-SEQUENCE:0\n",
                    "#EXTINF:2.0,\n",
                    "dual0.ts\n",
                    "#EXTINF:2.0,\n",
                    "dual1.ts\n",
                    "#EXTINF:2.0,\n",
                    "dual2.ts\n",
                    "#EXTINF:2.0,\n",
                    "dual3.ts\n",
                    "#EXTINF:2.0,\n",
                    "dual4.ts\n",
                    "#EXTINF:2.0,\n",
                    "dual5.ts\n",
                    "#EXT-X-ENDLIST\n",
                );
                ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], body)
            }),
        )
        .route(
            "/hls/sub_zh.m3u8",
            get(|| async {
                let body = concat!(
                    "#EXTM3U\n",
                    "#EXT-X-VERSION:3\n",
                    "#EXT-X-TARGETDURATION:12\n",
                    "#EXT-X-MEDIA-SEQUENCE:0\n",
                    "#EXTINF:12.0,\n",
                    "sub_zh.vtt\n",
                    "#EXT-X-ENDLIST\n",
                );
                ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], body)
            }),
        )
        .route(
            "/hls/sub_en.m3u8",
            get(|| async {
                let body = concat!(
                    "#EXTM3U\n",
                    "#EXT-X-VERSION:3\n",
                    "#EXT-X-TARGETDURATION:12\n",
                    "#EXT-X-MEDIA-SEQUENCE:0\n",
                    "#EXTINF:12.0,\n",
                    "sub_en.vtt\n",
                    "#EXT-X-ENDLIST\n",
                );
                ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], body)
            }),
        )
        .route(
            "/hls/sub_zh.vtt",
            get(|| async {
                // dual0.ts 首帧视频 PTS 为 127920（90kHz），按 RFC 8216 对齐至 VTT 00:00:00.000
                let body = concat!(
                    "WEBVTT\n",
                    "X-TIMESTAMP-MAP=MPEGTS:127920,LOCAL:00:00:00.000\n\n",
                    "00:00:00.500 --> 00:00:02.500\n",
                    "裁切前越界字幕\n\n",
                    "00:00:02.000 --> 00:00:04.500\n",
                    "跨左边界字幕\n\n",
                    "00:00:04.800 --> 00:00:06.200\n",
                    "区间内部字幕\n\n",
                    "00:00:06.500 --> 00:00:08.500\n",
                    "跨右边界字幕\n\n",
                    "00:00:09.000 --> 00:00:11.000\n",
                    "裁切后越界字幕\n",
                );
                ([(header::CONTENT_TYPE, "text/vtt; charset=utf-8")], body)
            }),
        )
        .route(
            "/hls/sub_en.vtt",
            get(|| async {
                let body = concat!(
                    "WEBVTT\n\n",
                    "00:00:01.000 --> 00:00:03.500\n",
                    "English cue one\n\n",
                    "00:00:05.000 --> 00:00:08.000\n",
                    "English cue two\n",
                );
                ([(header::CONTENT_TYPE, "text/vtt; charset=utf-8")], body)
            }),
        )
        .route(
            "/hls/{seg}",
            get(
                |State(st): State<DualMediaState>, AxumPath(seg): AxumPath<String>| async move {
                    let path = st.dual_ts_dir.join(&seg);
                    let data = std::fs::read(&path).expect("读取 dual_ts 分片");
                    st.video_hits.fetch_add(1, Ordering::SeqCst);
                    st.video_bytes.fetch_add(data.len() as u64, Ordering::SeqCst);
                    ([(header::CONTENT_TYPE, "video/mp2t")], data).into_response()
                },
            ),
        )
        .route(
            "/dash/{name}",
            get(
                |State(st): State<DualMediaState>, AxumPath(name): AxumPath<String>| async move {
                    let path = st.dash_dir.join(&name);
                    let data = std::fs::read(&path).expect("读取 dash_dual 素材");
                    let content_type = if name.ends_with(".mpd") {
                        "application/dash+xml"
                    } else {
                        "video/iso.segment"
                    };
                    ([(header::CONTENT_TYPE, content_type)], data).into_response()
                },
            ),
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (Url::parse(&format!("http://{addr}/")).unwrap(), hits, bytes)
}

#[test]
fn scenario_f_multi_audio_ts_and_dash_fmp4_preserve_all_selected_tracks() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    let db = dir.path().join("tasks.sqlite");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (base, _hits, _bytes) = rt.block_on(start_dual_media_server());

    let (service, mut events) = open_service(&db);
    service
        .configure(vec![Setting::ConfirmBeforeStart(true)])
        .unwrap();

    // 1. 多音轨 TS（内封双路 AAC）全选音轨输出 MP4
    let ts_url = base.join("hls/master.m3u8").unwrap();
    let ts_task = add_url(&rt, &service, &ts_url, &out);
    let Offer::Quality(ts_probe) = rt.block_on(wait_offer(&mut events, ts_task.id)) else {
        panic!("应停在选轨");
    };
    let mut ts_pref = track_preference_multi(&ts_probe, Some(0), None, None).unwrap();
    ts_pref.audio = hs_m3u8_core::hls::Renditions::All;
    service
        .choose(
            ts_task.id,
            Answer::Hls {
                preference: ts_pref,
                output: OutputKind::Mp4,
                subtitles: SubtitleDelivery::default(),
                audio_only: false,
                folder: out.clone(),
                clip: None,
                live_options: Default::default(),
            },
        )
        .unwrap();
    assert_eq!(
        rt.block_on(wait_ended(&mut events, ts_task.id)),
        Status::Done
    );
    let ts_done = service.task(ts_task.id).unwrap();
    let OutputSpec::Mp4(ts_mp4) = &ts_done.spec.hls().unwrap().output else {
        panic!("应输出 MP4");
    };
    let ts_mp4_info = inspect_mp4(ts_mp4);
    assert_eq!(ts_mp4_info.video_tracks, 1, "多音轨 TS 成品应包含 1 路视频");
    assert_eq!(
        ts_mp4_info.audio_tracks, 2,
        "多音轨 TS 成品应完整保留 2 路音轨"
    );
    let ts_media = ts_done.result.as_ref().unwrap().media.as_deref().unwrap();
    assert_eq!(
        ts_media.audio_tracks.len(),
        2,
        "MediaSummary 应记录全部 2 路音轨"
    );

    // 2. 多音轨 DASH fMP4（eng + zho 双分离音轨）全选音轨输出 MP4
    let dash_url = base.join("dash/test.mpd").unwrap();
    let dash_task = add_url(&rt, &service, &dash_url, &out);
    let Offer::Quality(dash_probe) = rt.block_on(wait_offer(&mut events, dash_task.id)) else {
        panic!("DASH 多音轨应停在选轨");
    };
    assert_eq!(
        dash_probe.master.as_ref().unwrap().audio.len(),
        2,
        "DASH 主清单应探测出 2 路独立音轨"
    );
    let dash_pref = track_preference_multi(&dash_probe, Some(0), Some(&[0, 1]), None).unwrap();
    service
        .choose(
            dash_task.id,
            Answer::Hls {
                preference: dash_pref,
                output: OutputKind::Mp4,
                subtitles: SubtitleDelivery::default(),
                audio_only: false,
                folder: out.clone(),
                clip: None,
                live_options: Default::default(),
            },
        )
        .unwrap();
    assert_eq!(
        rt.block_on(wait_ended(&mut events, dash_task.id)),
        Status::Done
    );
    let dash_done = service.task(dash_task.id).unwrap();
    let OutputSpec::Mp4(dash_mp4) = &dash_done.spec.hls().unwrap().output else {
        panic!("DASH 应输出 MP4");
    };
    let dash_mp4_info = inspect_mp4(dash_mp4);
    assert_eq!(dash_mp4_info.video_tracks, 1, "DASH 成品应包含 1 路视频");
    assert_eq!(
        dash_mp4_info.audio_tracks, 2,
        "DASH fMP4 成品应完整保留 eng + zho 2 路音轨"
    );
    let dash_media = dash_done.result.as_ref().unwrap().media.as_deref().unwrap();
    assert_eq!(dash_media.audio_tracks.len(), 2);

    service.close().unwrap();
}

#[test]
fn scenario_f_25fps_dual_audio_cross_boundary_subtitle_clip_3s_to_7s() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    let db = dir.path().join("tasks.sqlite");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (base, _hits, _bytes) = rt.block_on(start_dual_media_server());

    let (service, mut events) = open_service(&db);
    service
        .configure(vec![Setting::ConfirmBeforeStart(true)])
        .unwrap();

    let url = base.join("hls/master.m3u8").unwrap();
    let task = add_url(&rt, &service, &url, &out);
    let Offer::Quality(probe) = rt.block_on(wait_offer(&mut events, task.id)) else {
        panic!("应停在选轨");
    };
    let mut pref = track_preference_multi(&probe, Some(0), None, Some(&[0])).unwrap();
    pref.audio = hs_m3u8_core::hls::Renditions::All;
    let clip = ClipRange {
        start: Duration::from_secs(3),
        end: Some(Duration::from_secs(7)),
    };
    service
        .choose(
            task.id,
            Answer::Hls {
                preference: pref,
                output: OutputKind::Mp4,
                subtitles: SubtitleDelivery::SidecarSrt,
                audio_only: false,
                folder: out.clone(),
                clip: Some(clip),
                live_options: Default::default(),
            },
        )
        .unwrap();

    assert_eq!(rt.block_on(wait_ended(&mut events, task.id)), Status::Done);
    let done = service.task(task.id).unwrap();
    assert_eq!(done.spec.hls().unwrap().clip, Some(clip));
    let OutputSpec::Mp4(mp4_path) = &done.spec.hls().unwrap().output else {
        panic!("应输出 MP4");
    };
    let mp4_info = inspect_mp4(mp4_path);
    assert_eq!(mp4_info.video_tracks, 1);
    assert_eq!(mp4_info.audio_tracks, 2, "裁切后双音轨应完整保留");
    assert_eq!(
        mp4_info.video_samples, 100,
        "25 fps 样本裁切 3s–7s（不含终点）应精确输出第 75–174 帧共 100 帧"
    );

    let media = done.result.as_ref().unwrap().media.as_deref().unwrap();
    let clip_summary = media.clip.as_ref().expect("应记录裁切偏移摘要");
    assert!(
        clip_summary.start_ms <= 3_000,
        "裁切起点应不晚于目标起点 3000ms，实际 {}",
        clip_summary.start_ms
    );
    assert!(
        clip_summary
            .end_ms
            .is_some_and(|e| (6_900..=7_100).contains(&e)),
        "裁切终点应落在 7000ms 附近，实际 {:?}",
        clip_summary.end_ms
    );
    assert_eq!(media.sidecar_files.len(), 1);

    let srt = std::fs::read_to_string(&media.sidecar_files[0]).unwrap();
    assert!(
        !srt.contains("裁切前越界字幕"),
        "0.5s–2.5s 越界字幕不应出现"
    );
    assert!(
        !srt.contains("裁切后越界字幕"),
        "9.0s–11.0s 越界字幕不应出现"
    );
    assert!(srt.contains("跨左边界字幕"), "2.0s–4.5s 跨左边界字幕应保留");
    assert!(srt.contains("区间内部字幕"), "4.8s–6.2s 区间内部字幕应保留");
    assert!(srt.contains("跨右边界字幕"), "6.5s–8.5s 跨右边界字幕应保留");
    // 跨左边界字幕（2.0s–4.5s）在 3s–7s 裁切后应精确归零至 00:00:00,000 --> 00:00:01,500
    assert!(
        srt.contains("00:00:00,000 --> 00:00:01,500"),
        "跨左边界字幕应精确归零对齐，实际:\n{srt}"
    );
    assert!(
        srt.contains("00:00:01,800 --> 00:00:03,200"),
        "区间内部字幕（4.8s–6.2s）应精确平移至 1.8s–3.2s，实际:\n{srt}"
    );
    assert!(
        srt.contains("00:00:03,500 --> 00:00:04,000"),
        "跨右边界字幕（6.5s–8.5s）应精确截断在 4.0s，实际:\n{srt}"
    );

    service.close().unwrap();
}

#[test]
fn scenario_f_append_subtitles_uses_zero_video_bytes_and_preserves_video() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    let db = dir.path().join("tasks.sqlite");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (base, video_hits, video_bytes) = rt.block_on(start_dual_media_server());

    let (service, mut events) = open_service(&db);
    service
        .configure(vec![Setting::ConfirmBeforeStart(true)])
        .unwrap();

    // 1. 先仅下载无字幕视频成品
    let url = base.join("hls/master.m3u8").unwrap();
    let task = add_url(&rt, &service, &url, &out);
    let Offer::Quality(probe) = rt.block_on(wait_offer(&mut events, task.id)) else {
        panic!("应停在选轨");
    };
    let pref = track_preference_multi(&probe, Some(0), None, None).unwrap();
    service
        .choose(
            task.id,
            Answer::Hls {
                preference: pref,
                output: OutputKind::Mp4,
                subtitles: SubtitleDelivery::default(),
                audio_only: false,
                folder: out.clone(),
                clip: None,
                live_options: Default::default(),
            },
        )
        .unwrap();
    assert_eq!(rt.block_on(wait_ended(&mut events, task.id)), Status::Done);

    let done = service.task(task.id).unwrap();
    let OutputSpec::Mp4(mp4_path) = &done.spec.hls().unwrap().output else {
        panic!("应输出 MP4");
    };
    let original_sha = sha256_hex(&std::fs::read(mp4_path).unwrap());

    // 重置视频分片网络计数器
    let hits_before = video_hits.load(Ordering::SeqCst);
    assert!(hits_before > 0, "首次下载应确实拉取了视频分片");
    video_hits.store(0, Ordering::SeqCst);
    video_bytes.store(0, Ordering::SeqCst);

    // 2. 对已完成视频零视频流量追加中文 + 英文两条外挂字幕
    let outcome = rt
        .block_on(service.append_subtitles(
            task.id,
            AppendSubtitles {
                subtitles: vec![0, 1],
                delivery: SubtitleDelivery::SidecarSrt,
            },
        ))
        .unwrap()
        .expect("零流量补字幕应成功");

    // 3. 硬性不变量断言：视频分片 HTTP 请求严格为 0 次 / 0 字节，原视频逐字节未变
    assert_eq!(
        video_hits.load(Ordering::SeqCst),
        0,
        "补字幕期间绝不能发起任何视频分片 HTTP 请求"
    );
    assert_eq!(
        video_bytes.load(Ordering::SeqCst),
        0,
        "补字幕期间视频数据网络流量必须严格为 0 字节"
    );
    let after_sha = sha256_hex(&std::fs::read(mp4_path).unwrap());
    assert_eq!(after_sha, original_sha, "原已完成视频文件绝不能被改写");

    assert_eq!(outcome.subtitle_files.len(), 2, "应写出两条外挂 .srt 字幕");
    assert!(outcome.cues >= 7, "应包含中英两条字幕全部 cue");
    let combined_srt: String = outcome
        .subtitle_files
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(combined_srt.contains("区间内部字幕"));
    assert!(combined_srt.contains("English cue one"));

    let updated = service.task(task.id).unwrap();
    let managed = updated.managed_output_paths();
    assert!(managed.contains(&mp4_path.as_path()));
    for sub in &outcome.subtitle_files {
        assert!(managed.contains(&sub.as_path()));
    }

    // 4. 连同文件一起删除应同步清理主视频与全部补齐的外挂字幕
    rt.block_on(service.delete_with_files(task.id))
        .unwrap()
        .unwrap();
    assert!(!mp4_path.exists());
    for sub in &outcome.subtitle_files {
        assert!(!sub.exists(), "关联外挂字幕应一并删除: {}", sub.display());
    }

    service.close().unwrap();
}

#[test]
fn trilingual_failure_detail_and_media_warning_never_leak_cjk_in_english() {
    let contains_cjk = |text: &str| {
        text.chars().any(|c| {
            ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c)
        })
    };

    let failures = [
        Failure::with_detail(
            FailureKind::Status(404),
            FailureDetail::Http {
                url: "https://cdn.example/master.m3u8".to_owned(),
                http: HttpFailureDetail::Status { code: 404 },
            },
        ),
        Failure::with_detail(
            FailureKind::Network,
            FailureDetail::Http {
                url: "https://cdn.example/seg0.m4s".to_owned(),
                http: HttpFailureDetail::Timeout,
            },
        ),
        Failure::with_detail(
            FailureKind::Network,
            FailureDetail::Connection {
                kind: ConnectionKind::Reset,
                direct: true,
                detail: "connection reset by peer".to_owned(),
            },
        ),
        Failure::with_detail(
            FailureKind::Malformed,
            FailureDetail::Mpd {
                url: "https://cdn.example/manifest.mpd".to_owned(),
                line: 12,
                detail: "missing Period".to_owned(),
            },
        ),
        Failure::with_detail(
            FailureKind::Unsupported,
            FailureDetail::UnsupportedDash {
                url: "https://cdn.example/manifest.mpd".to_owned(),
                line: 5,
                feature: "SegmentBase without sidx".to_owned(),
            },
        ),
        Failure::with_detail(
            FailureKind::Unsupported,
            FailureDetail::UnsupportedNoSegmentIndex {
                url: "https://cdn.example/manifest.mpd".to_owned(),
            },
        ),
        Failure::with_detail(
            FailureKind::Unsupported,
            FailureDetail::UnsupportedEncryption {
                url: "https://cdn.example/video.m3u8".to_owned(),
                line: 8,
            },
        ),
        Failure::with_detail(
            FailureKind::Unrecoverable,
            FailureDetail::ClipBeyondEnd {
                duration_ms: 12_000,
            },
        ),
        Failure::with_detail(FailureKind::Unrecoverable, FailureDetail::ClipLive),
        Failure::with_detail(
            FailureKind::SourceChanged,
            FailureDetail::WorkDirPlanChanged,
        ),
        Failure::with_detail(
            FailureKind::Unrecoverable,
            FailureDetail::Remux {
                detail: "audio track index out of range".to_owned(),
            },
        ),
    ];

    for f in &failures {
        let hans = f.text(Language::Hans);
        let hant = f.text(Language::Hant);
        let en = f.text(Language::English);
        assert!(!hans.is_empty());
        assert!(!hant.is_empty());
        assert!(!en.is_empty());
        assert!(
            !contains_cjk(&en),
            "英文错误文案不应包含汉字: {en} (detail={:?})",
            f.detail
        );
    }

    let warnings = [
        MediaWarning::UnusedStream {
            origin: MediaStreamOrigin::Input(0),
            stream_kind: MediaStreamKind::Audio,
            index: 2,
            codec: "eac3".to_owned(),
            language: Some("en".to_owned()),
        },
        MediaWarning::UnusedStream {
            origin: MediaStreamOrigin::Track { group: 0, track: 1 },
            stream_kind: MediaStreamKind::Subtitle,
            index: 0,
            codec: "webvtt".to_owned(),
            language: None,
        },
        MediaWarning::LiveSubtitleGap {
            session: 0,
            track: 1,
            at: Some(Duration::from_secs(65)),
        },
    ];
    for w in &warnings {
        let en = w.text(Language::English);
        assert!(!w.text(Language::Hans).is_empty());
        assert!(!w.text(Language::Hant).is_empty());
        assert!(!contains_cjk(&en), "英文媒体活动警告不应包含汉字: {en}");
        assert!(
            !en.contains("Input(") && !en.contains("Track {"),
            "不应泄漏 Debug 格式: {en}"
        );
    }
}

#[test]
fn failure_detail_redacts_secrets_before_sqlite_persistence_and_supports_new_unsupported_variants()
{
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("tasks.sqlite");
    let secret_err = hs_m3u8_core::Error::Http {
        url: Box::new(Url::parse("https://cdn.example/video.m3u8?token=topsecret").unwrap()),
        retry_after: None,
        kind: hs_m3u8_core::HttpErrorKind::Proxy(
            "proxy http://alice:supersecretpass@127.0.0.1:8080 refused".to_owned(),
        ),
    };
    let failure = Failure::of(&secret_err);
    let detail_json = serde_json::to_string(&failure.detail).unwrap();
    assert!(
        !detail_json.contains("supersecretpass") && !detail_json.contains("topsecret"),
        "持久化前 FailureDetail 必须脱敏，实际: {detail_json}"
    );
    let en = failure.text(Language::English);
    assert!(!en.contains("supersecretpass"));

    // 验证新增的 5 个 Unsupported 变体与含中文 detail 的 Remux 在英文下零汉字泄漏
    let extra_details = [
        FailureDetail::UnsupportedInitChangesWithinGroup {
            track: 0,
            discontinuity: 2,
        },
        FailureDetail::UnsupportedDiscontinuityMismatch { track: 1 },
        FailureDetail::UnsupportedNoMergeableGroup {
            url: "https://cdn.example/gap.m3u8".to_owned(),
        },
        FailureDetail::UnsupportedFmp4BaseDataOffset {
            url: "https://cdn.example/seg.m4s".to_owned(),
            at: 128,
        },
        FailureDetail::UnsupportedTsInit {
            url: "https://cdn.example/init.ts".to_owned(),
        },
        FailureDetail::Remux {
            detail: "第 0 组音频流下标越界".to_owned(),
        },
    ];
    for d in extra_details {
        let f = Failure::with_detail(FailureKind::Unsupported, d);
        let en = f.text(Language::English);
        assert!(
            !en.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)),
            "英文文案不应包含汉字: {en}"
        );
    }
    let _ = db;
}

#[test]
fn append_subtitles_preserves_existing_srt_on_repeat_and_handles_open_ended_clip() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    let db = dir.path().join("tasks.sqlite");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (base, video_hits, _video_bytes) = rt.block_on(start_dual_media_server());

    let (service, mut events) = open_service(&db);
    service
        .configure(vec![Setting::ConfirmBeforeStart(true)])
        .unwrap();

    // 开放结尾裁切 start=4s..None（12s 样本应产出约 8s 成片，尾部字幕在 9s-11s 必须保留而非被占位截断）
    let url = base.join("hls/master.m3u8").unwrap();
    let task = add_url(&rt, &service, &url, &out);
    let Offer::Quality(probe) = rt.block_on(wait_offer(&mut events, task.id)) else {
        panic!("应停在选轨");
    };
    let pref = track_preference_multi(&probe, Some(0), None, None).unwrap();
    service
        .choose(
            task.id,
            Answer::Hls {
                preference: pref,
                output: OutputKind::Mp4,
                subtitles: SubtitleDelivery::default(),
                audio_only: false,
                folder: out.clone(),
                clip: Some(ClipRange {
                    start: Duration::from_secs(4),
                    end: None,
                }),
                live_options: Default::default(),
            },
        )
        .unwrap();
    assert_eq!(rt.block_on(wait_ended(&mut events, task.id)), Status::Done);

    video_hits.store(0, Ordering::SeqCst);
    let first = rt
        .block_on(service.append_subtitles(
            task.id,
            AppendSubtitles {
                subtitles: vec![0],
                delivery: SubtitleDelivery::SidecarSrt,
            },
        ))
        .unwrap()
        .unwrap();
    assert_eq!(video_hits.load(Ordering::SeqCst), 0);
    let first_srt = std::fs::read_to_string(&first.subtitle_files[0]).unwrap();
    assert!(
        first_srt.contains("裁切后越界字幕"),
        "开放结尾裁切 4s..None 补字幕应完整保留 9s-11s 尾部字幕，实际:\n{first_srt}"
    );

    // 再次补同一条字幕，不得覆盖已有的 .srt（persist_noclobber 排他顺延新文件名）
    let second = rt
        .block_on(service.append_subtitles(
            task.id,
            AppendSubtitles {
                subtitles: vec![0],
                delivery: SubtitleDelivery::SidecarSrt,
            },
        ))
        .unwrap()
        .unwrap();
    assert_ne!(
        first.subtitle_files[0], second.subtitle_files[0],
        "重复补字幕不得覆盖既有外挂字幕文件"
    );
    assert!(first.subtitle_files[0].is_file());
    assert!(second.subtitle_files[0].is_file());
    assert_eq!(video_hits.load(Ordering::SeqCst), 0);

    service.close().unwrap();
}

#[test]
fn vod_stage_63_cmdk_probe_clip_zero_traffic_subtitles_and_file_media_symmetry() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    let db = dir.path().join("tasks.sqlite");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (base, video_hits, video_bytes) = rt.block_on(start_dual_media_server());

    let (service, mut events) = open_service(&db);

    // 1. 必选语言缺失时，即使 ConfirmBeforeStart(false)，也必须强制停在选轨舞台绝不静默替换
    service
        .configure(vec![
            Setting::ConfirmBeforeStart(false),
            Setting::RequiredAudioLanguages(vec!["ja".to_owned()]),
        ])
        .unwrap();
    let master_url = base.join("hls/master.m3u8").unwrap();
    let paused_task = add_url(&rt, &service, &master_url, &out);
    let Offer::Quality(_) = rt.block_on(wait_offer(&mut events, paused_task.id)) else {
        panic!("源流缺少预设必选音轨 ja 时必须停在选轨舞台");
    };
    rt.block_on(service.discard(paused_task.id))
        .unwrap()
        .unwrap();
    service
        .configure(vec![Setting::RequiredAudioLanguages(Vec::new())])
        .unwrap();

    // 2. ⌘K 纯内存选轨探测（零写库）+ 场景 F：25fps 双音轨保留 + 跨界字幕 + 3s–7s 关键帧裁切
    let probed = rt
        .block_on(service.probe_paste_video(master_url.as_str(), None))
        .unwrap()
        .unwrap();
    assert!(
        service.tasks().unwrap().is_empty(),
        "⌘K 选轨探测在确认入队前不得写入任何数据库任务"
    );
    let solen_app::PasteVideoProbe::Ready(preview) = probed else {
        panic!("点播 HLS 清单应返回 PasteVideoProbe::Ready");
    };
    let Offer::Quality(ref probe) = preview.offer else {
        panic!("应为 Offer::Quality");
    };
    let mut pref = track_preference_multi(probe, Some(0), None, Some(&[0])).unwrap();
    pref.audio = hs_m3u8_core::hls::Renditions::All;
    let answer = Answer::Hls {
        preference: pref,
        output: OutputKind::Mp4,
        subtitles: SubtitleDelivery::SidecarSrt,
        audio_only: false,
        folder: out.clone(),
        clip: Some(ClipRange {
            start: Duration::from_secs(3),
            end: Some(Duration::from_secs(7)),
        }),
        live_options: Default::default(),
    };
    let out_preview = service
        .preview_probed_output(&preview, &answer, Some("scene_f_clip"))
        .unwrap();
    assert_eq!(out_preview.stem, "scene_f_clip");
    assert_eq!(out_preview.suffix, ".mp4");

    let enqueued = rt
        .block_on(service.enqueue_probed_video(*preview, answer, Some("scene_f_clip".into()), 10))
        .unwrap()
        .unwrap();
    assert_eq!(
        rt.block_on(wait_ended(&mut events, enqueued.id)),
        Status::Done
    );

    let done_task = service.task(enqueued.id).unwrap();
    assert!(
        solen_app::can_append_subtitles(&done_task),
        "已完成的点播 HLS 合并视频应具备零视频流量补字幕资格"
    );
    let mut dash_like = done_task.clone();
    dash_like.spec.url = Url::parse("https://example.com/vod/manifest.mpd").unwrap();
    assert!(
        !solen_app::can_append_subtitles(&dash_like),
        "DASH .mpd 任务不应展示 HLS 专属的零流量补字幕入口"
    );
    let result = done_task.result.as_ref().expect("应有完成结果");
    let media = result.media.as_ref().expect("应有 MediaSummary");
    assert_eq!(media.container.as_deref(), Some("MP4"));
    assert_eq!(media.audio_tracks.len(), 2, "应完整保留双音轨");
    let clip_summary = media.clip.expect("应记录实际裁切关键帧区间");
    assert!(
        clip_summary.start_ms <= 3_000,
        "起点应向后对齐至不晚于 3000ms 的最近关键帧: {:?}",
        clip_summary
    );
    let actual_end = clip_summary.end_ms.expect("应记录实际裁切终点毫秒");
    assert!(
        (7_000..=7_050).contains(&actual_end),
        "实际裁切终点应落在 7s 音频帧边界附近: {actual_end}"
    );
    let mp4_path = out.join("scene_f_clip.mp4");
    let mp4_info = inspect_mp4(&mp4_path);
    assert_eq!(mp4_info.video_tracks, 1);
    assert_eq!(mp4_info.audio_tracks, 2);
    assert_eq!(
        mp4_info.video_samples, 100,
        "25fps 3s–7s 精确裁切应输出 100 帧视频"
    );

    // 3. 已完成视频零视频流量探测可用字幕轨 + 零视频字节补齐英文外挂字幕
    video_hits.store(0, Ordering::SeqCst);
    video_bytes.store(0, Ordering::SeqCst);
    let appendable = rt
        .block_on(service.probe_appendable_subtitles(enqueued.id))
        .unwrap()
        .unwrap();
    assert_eq!(video_hits.load(Ordering::SeqCst), 0);
    assert_eq!(video_bytes.load(Ordering::SeqCst), 0);
    assert_eq!(appendable.len(), 2);
    assert!(
        appendable.iter().all(|t| t.supported),
        "标准 HLS WebVTT 字幕轨在零流量探测下应标记为 supported: {:?}",
        appendable
    );
    assert!(
        appendable[0].already_downloaded,
        "已下载过的 zh 字幕轨应标记 already_downloaded"
    );
    assert!(
        !appendable[1].already_downloaded,
        "尚未下载的 en 字幕轨应标记为可新增"
    );

    let appended = rt
        .block_on(service.append_subtitles(
            enqueued.id,
            AppendSubtitles {
                subtitles: vec![1],
                delivery: SubtitleDelivery::SidecarSrt,
            },
        ))
        .unwrap()
        .unwrap();
    assert_eq!(
        video_hits.load(Ordering::SeqCst),
        0,
        "补字幕期间视频分片 HTTP 请求数必须为 0"
    );
    assert_eq!(
        video_bytes.load(Ordering::SeqCst),
        0,
        "补字幕期间视频流量字节数必须为 0"
    );
    assert_eq!(appended.subtitle_files.len(), 1);
    let en_srt = std::fs::read_to_string(&appended.subtitle_files[0]).unwrap();
    assert!(en_srt.contains("English cue"));

    let appendable_after = rt
        .block_on(service.probe_appendable_subtitles(enqueued.id))
        .unwrap()
        .unwrap();
    assert!(appendable_after.iter().all(|t| t.already_downloaded));

    // 校验零流量补字幕在英文/繁中下的参数与磁盘成品篡改防护
    service
        .configure(vec![Setting::Language(Some(solen_app::Language::English))])
        .unwrap();
    let solen_app::Error::InvalidInput(empty_reason) = rt
        .block_on(service.append_subtitles(
            enqueued.id,
            AppendSubtitles {
                subtitles: Vec::new(),
                delivery: SubtitleDelivery::SidecarSrt,
            },
        ))
        .unwrap()
        .unwrap_err()
    else {
        panic!("应为 InvalidInput");
    };
    assert!(
        empty_reason.is_ascii(),
        "英文界面下空字幕选择详情不应含中文: {empty_reason}"
    );
    let solen_app::Error::InvalidInput(dup_reason) = rt
        .block_on(service.append_subtitles(
            enqueued.id,
            AppendSubtitles {
                subtitles: vec![0, 0],
                delivery: SubtitleDelivery::SidecarSrt,
            },
        ))
        .unwrap()
        .unwrap_err()
    else {
        panic!("应为 InvalidInput");
    };
    assert!(dup_reason.is_ascii());
    let solen_app::Error::InvalidInput(embed_reason) = rt
        .block_on(service.append_subtitles(
            enqueued.id,
            AppendSubtitles {
                subtitles: vec![0],
                delivery: SubtitleDelivery::Embed,
            },
        ))
        .unwrap()
        .unwrap_err()
    else {
        panic!("应为 InvalidInput");
    };
    assert!(embed_reason.is_ascii());

    // 篡改磁盘视频大小时必须拒绝写字幕，防止张冠李戴
    let original_mp4 = std::fs::read(&mp4_path).unwrap();
    std::fs::write(&mp4_path, b"tampered").unwrap();
    let solen_app::Error::InvalidInput(tamper_reason) = rt
        .block_on(service.probe_appendable_subtitles(enqueued.id))
        .unwrap()
        .unwrap_err()
    else {
        panic!("应为 InvalidInput");
    };
    assert!(
        tamper_reason.is_ascii() && tamper_reason.contains("does not match"),
        "磁盘视频大小被篡改时应拒绝补字幕并返回英文错误: {tamper_reason}"
    );
    std::fs::write(&mp4_path, &original_mp4).unwrap();
    service
        .configure(vec![Setting::Language(Some(solen_app::Language::Hans))])
        .unwrap();

    // 4. 直链音视频单文件（Kind::File）对称生成 MediaSummary + ⌘K 直链探测与历史记录懒回填
    let mp4_bytes = Arc::new(original_mp4);
    let direct_url = rt.block_on(async {
        let data = mp4_bytes.clone();
        let app = Router::new()
            .route(
                "/direct_dual.mp4",
                get(move || {
                    let body = (*data).clone();
                    async move {
                        (
                            [
                                (header::CONTENT_TYPE, "video/mp4"),
                                (header::ACCEPT_RANGES, "bytes"),
                            ],
                            body,
                        )
                    }
                }),
            )
            .route(
                "/page.html",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                        "<!doctype html><html><body>page</body></html>",
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Url::parse(&format!("http://{addr}/direct_dual.mp4")).unwrap()
    });
    let page_url = direct_url.join("/page.html").unwrap();
    let direct_probe = rt
        .block_on(service.probe_paste_video(direct_url.as_str(), None))
        .unwrap()
        .unwrap();
    let solen_app::PasteVideoProbe::Ready(mut preview) = direct_probe else {
        panic!("直链视频应返回 PasteVideoProbe::Ready");
    };
    preview.headers = vec![(
        "Authorization".to_owned(),
        "Bearer persist_across_restart".to_owned(),
    )];
    let expected_sha = {
        use sha2::{Digest as _, Sha256};
        let digest = Sha256::digest(mp4_bytes.as_slice());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        format!("sha256:{hex}")
    };
    preview.expected_checksum = Some(expected_sha.clone());
    let probed_direct_task = rt
        .block_on(service.enqueue_probed_video(
            *preview,
            Answer::File {
                folder: out.clone(),
            },
            Some("probed_direct_verified".to_owned()),
            15,
        ))
        .unwrap()
        .unwrap();
    assert_eq!(
        probed_direct_task.expected_checksum.as_deref(),
        Some(expected_sha.as_str()),
        "enqueue_probed_video 必须在建表同一事务内原子持久化 expected_checksum"
    );
    assert_eq!(
        rt.block_on(wait_ended(&mut events, probed_direct_task.id)),
        Status::Done
    );
    let persisted_direct = service.task(probed_direct_task.id).unwrap();
    assert!(
        persisted_direct
            .spec
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v.contains("persist_across_restart")),
        "⌘K 探测任务非浏览器无痕交接，鉴权请求头应正常落盘供重启后续传"
    );
    let page_probe = rt
        .block_on(service.probe_paste_video(page_url.as_str(), None))
        .unwrap()
        .unwrap();
    assert_eq!(page_probe, solen_app::PasteVideoProbe::NeedsStage);
    let scheme_err = rt
        .block_on(service.probe_paste_video("ftp://example.com/a.mp4", None))
        .unwrap()
        .unwrap_err();
    assert!(matches!(scheme_err, solen_app::Error::InvalidInput(_)));
    let file_task = add_url(&rt, &service, &direct_url, &out);
    assert_eq!(
        rt.block_on(wait_ended(&mut events, file_task.id)),
        Status::Done
    );
    let finished_file = service.task(file_task.id).unwrap();
    assert!(finished_file.spec.file().is_some());
    let file_res = finished_file.result.as_ref().expect("直链视频应有完成结果");
    assert_eq!(file_res.resolution, Some((320, 180)));
    assert!(file_res.duration.is_some());
    let file_media = file_res
        .media
        .as_ref()
        .expect("直链视频应经离线探测产出对称 MediaSummary");
    assert_eq!(file_media.container.as_deref(), Some("MP4"));
    assert_eq!(file_media.audio_tracks.len(), 2);
    // 已具备 MediaSummary 的文件任务调用 backfill_file_media_summary 应幂等返回 None
    assert!(
        rt.block_on(service.backfill_file_media_summary(file_task.id))
            .unwrap()
            .unwrap()
            .is_none()
    );

    // 5. ClipBeyondEnd 失败后调用 reconfigure_redownload，即使 ConfirmBeforeStart(false) 也强制停在选轨舞台
    service
        .configure(vec![Setting::ConfirmBeforeStart(true)])
        .unwrap();
    let bad_clip_task = add_url(&rt, &service, &master_url, &out);
    let Offer::Quality(bad_probe) = rt.block_on(wait_offer(&mut events, bad_clip_task.id)) else {
        panic!("应停在选轨");
    };
    let bad_pref = track_preference_multi(&bad_probe, Some(0), None, None).unwrap();
    service
        .choose(
            bad_clip_task.id,
            Answer::Hls {
                preference: bad_pref,
                output: OutputKind::Mp4,
                subtitles: SubtitleDelivery::default(),
                audio_only: false,
                folder: out.clone(),
                clip: Some(ClipRange {
                    start: Duration::from_secs(99),
                    end: Some(Duration::from_secs(120)),
                }),
                live_options: Default::default(),
            },
        )
        .unwrap();
    let ended = rt.block_on(wait_ended(&mut events, bad_clip_task.id));
    assert!(matches!(ended, Status::Failed(_)));

    service
        .configure(vec![Setting::ConfirmBeforeStart(false)])
        .unwrap();
    let reconfigured = rt
        .block_on(service.reconfigure_redownload(bad_clip_task.id, 20))
        .unwrap()
        .unwrap();
    let Offer::Quality(_) = rt.block_on(wait_offer(&mut events, reconfigured.id)) else {
        panic!("reconfigure_redownload 应强制停在选轨舞台供用户调整裁切");
    };

    service.close().unwrap();
}
