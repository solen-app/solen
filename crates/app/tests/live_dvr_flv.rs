//! `v0.8.1` 场景 G 硬性集成验收测试（`solen#65`）：
//! 1. HLS 滑窗回看（`FromEnd`、`WindowStart + max_duration` 建模「只下当前滑窗」）与模拟应用重启后接着续录剩余时长；
//! 2. 直播字幕轨中途 404 / 断流时，音视频主轨零中断录完，`TrackProgress::unrecorded_tail`、`Event::MediaWarning(LiveSubtitleGap)` 与 `MediaSummary::live_tails` 准确报告字幕缺口；
//! 3. HTTP-FLV 实时直播流：模拟中途断流自动重连 + 时间戳跳变自动切段 + 手动 `stop` 收尾 + 直播禁用单任务限速 + 自动关机安全门禁拦截，并对所有产出分段逐一用 FFmpeg `probe_media` 与 `verify_media_digest` 核验 100% 完整可解码。

use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use hs_m3u8_core::Url;
use hs_m3u8_core::hls::{Preference, Renditions};
use solen_app::{
    AfterQueueAction, AfterQueueBlockReason, AfterQueueGate, Answer, Error, Event,
    FlvLiveContainer, FlvLiveStage, Kind, LiveRecordOptions, LiveStartMode, MediaWarning, Offer,
    OutputKind, Service, Setting, Status, Store, SubtitleDelivery, TaskId, UnpreservedItem,
    evaluate_after_queue_gate,
};
use solen_toolbox::{
    CancelToken, ConflictPolicy, RemuxRequest, StreamKind, SubtitleCompatPolicy, TargetContainer,
    probe_media, run_remux, verify_media_digest,
};
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};

fn open_service(store: &Path) -> (Service, mpsc::UnboundedReceiver<Event>) {
    Service::new(
        Store::open(store).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        solen_app::TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        solen_app::PluginConfig::without_plugins(std::env::temp_dir().join("solen-no-plugins")),
    )
    .unwrap()
}

fn fixture_ts_segments() -> Vec<Vec<u8>> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/dual_ts");
    (0..6)
        .map(|i| std::fs::read(dir.join(format!("dual{i}.ts"))).expect("读取测试 TS 分片"))
        .collect()
}

async fn wait_offer(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId) -> Offer {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("等待 Offer 超时")
            .expect("事件通道关闭");
        if let Event::Stage {
            id: tid,
            stage: Some(stage),
        } = ev
            && tid == id
            && let solen_app::Stage::Asking(offer) = *stage
        {
            return offer;
        }
    }
}

async fn wait_ended(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId) -> Status {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("等待任务结束超时")
            .expect("事件通道关闭");
        if let Event::Ended {
            id: tid, status, ..
        } = ev
            && tid == id
            && !matches!(status, Status::Waiting(_))
        {
            return status;
        }
    }
}

/// 用内置静态 FFmpeg 将真实可解码 TS 样本转封装为 MP4，再提取真实 H.264/AAC 包拼装为 100% 真解码合法 FLV 字节流。
fn build_decodable_flv_bytes(tmp: &Path, base_ts_ms: u32, with_header: bool) -> Vec<u8> {
    let ts_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/media/ts_a/seg0.ts")
        .canonicalize()
        .expect("ts_a/seg0.ts 存在");
    let mp4_path = tmp.join(format!("seed-{base_ts_ms}.mp4"));
    if !mp4_path.exists() {
        let req = RemuxRequest {
            input: ts_path,
            output: Some(mp4_path.clone()),
            container: TargetContainer::Mp4,
            conflict: ConflictPolicy::AutoNumber,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: None,
            preserve_chapters: false,
            preserve_cover: false,
            preserve_metadata: false,
            subtitle_policy: SubtitleCompatPolicy::default(),
        };
        let mut cb = |_| {};
        run_remux(&req, &CancelToken::new(), &mut cb).expect("样本转封装为 MP4 供 FLV 构造");
    }

    let mut input = solen_toolbox::ffi::InputContext::open(&mp4_path, CancelToken::new())
        .expect("打开样本 MP4");
    let streams = input.streams();
    let video = streams
        .iter()
        .find(|s| s.kind == StreamKind::Video)
        .cloned()
        .expect("含视频轨");
    let audio = streams
        .iter()
        .find(|s| s.kind == StreamKind::Audio)
        .cloned();

    let mut out = Vec::new();
    let has_audio = audio.is_some();
    if with_header {
        let flags = 0x01 | if has_audio { 0x04 } else { 0x00 };
        out.extend_from_slice(&[b'F', b'L', b'V', 1, flags, 0, 0, 0, 9]);
    }

    fn push_tag(buf: &mut Vec<u8>, tag_type: u8, ts_ms: u32, payload: &[u8]) {
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.push(tag_type);
        let len = payload.len() as u32;
        buf.push(((len >> 16) & 0xFF) as u8);
        buf.push(((len >> 8) & 0xFF) as u8);
        buf.push((len & 0xFF) as u8);
        buf.push(((ts_ms >> 16) & 0xFF) as u8);
        buf.push(((ts_ms >> 8) & 0xFF) as u8);
        buf.push((ts_ms & 0xFF) as u8);
        buf.push(((ts_ms >> 24) & 0xFF) as u8);
        buf.extend_from_slice(&[0, 0, 0]);
        buf.extend_from_slice(payload);
    }

    // Video Sequence Header (AVCC)
    if !video.extradata.is_empty() {
        let mut vseq = vec![0x17, 0x00, 0, 0, 0];
        vseq.extend_from_slice(&video.extradata);
        push_tag(&mut out, 9, base_ts_ms, &vseq);
    }
    // Audio Sequence Header (AAC ASC)
    if let Some(ref a) = audio
        && !a.extradata.is_empty()
    {
        let mut aseq = vec![0xAF, 0x00];
        aseq.extend_from_slice(&a.extradata);
        push_tag(&mut out, 8, base_ts_ms, &aseq);
    }

    let mut pkt = solen_toolbox::ffi::Packet::new().unwrap();
    while input.read_packet(&mut pkt).unwrap() {
        let Some(idx) = pkt.stream_index() else {
            continue;
        };
        let raw = pkt.raw_ref();
        let src_tb = input.stream_time_base(idx).unwrap();
        let dts_ms = solen_toolbox::ffi::rescale_ts(
            if raw.dts != i64::MIN {
                raw.dts
            } else {
                raw.pts
            },
            src_tb,
            solen_toolbox::ffi::MILLIS_TB,
        )
        .max(0) as u32;
        let pts_ms = solen_toolbox::ffi::rescale_ts(
            if raw.pts != i64::MIN {
                raw.pts
            } else {
                raw.dts
            },
            src_tb,
            solen_toolbox::ffi::MILLIS_TB,
        )
        .max(dts_ms as i64) as u32;
        let cts = pts_ms.saturating_sub(dts_ms);

        if idx == video.index {
            let mut payload = Vec::with_capacity(5 + pkt.data().len());
            payload.push(if pkt.is_keyframe() { 0x17 } else { 0x27 });
            payload.push(0x01);
            payload.push(((cts >> 16) & 0xFF) as u8);
            payload.push(((cts >> 8) & 0xFF) as u8);
            payload.push((cts & 0xFF) as u8);
            payload.extend_from_slice(pkt.data());
            push_tag(&mut out, 9, base_ts_ms.saturating_add(dts_ms), &payload);
        } else if audio.as_ref().is_some_and(|a| a.index == idx) {
            let mut payload = Vec::with_capacity(2 + pkt.data().len());
            payload.push(0xAF);
            payload.push(0x01);
            payload.extend_from_slice(pkt.data());
            push_tag(&mut out, 8, base_ts_ms.saturating_add(dts_ms), &payload);
        }
    }
    out
}

/// 场景 G-1：HLS 直播滑窗回看（`FromEnd` 与 `WindowStart + max_duration` 建模「只下当前滑窗」）+ 模拟应用重启续录剩余时长。
#[test]
fn hls_live_dvr_window_start_from_end_and_restart_resume_remaining_duration() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let db = dir.path().join("tasks.sqlite");

    let segs = Arc::new(fixture_ts_segments());

    // 1. 先测试 FromEnd(4s)：当前滑窗有 6 片（0..5，每片 2s，共 12s），选 FromEnd(4s) 应只拉取末尾 2 片而非从 0 开始
    #[derive(Clone)]
    struct FromEndState {
        segs: Arc<Vec<Vec<u8>>>,
        fetched: Arc<std::sync::Mutex<Vec<usize>>>,
        playlist_hits: Arc<AtomicUsize>,
    }
    let fe_state = FromEndState {
        segs: segs.clone(),
        fetched: Arc::new(std::sync::Mutex::new(Vec::new())),
        playlist_hits: Arc::new(AtomicUsize::new(0)),
    };
    let fe_router = Router::new()
        .route(
            "/fromend.m3u8",
            get(|State(st): State<FromEndState>| async move {
                let hit = st.playlist_hits.fetch_add(1, Ordering::SeqCst);
                let mut m3u8 = String::from(
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n",
                );
                for i in 0..6 {
                    m3u8.push_str(&format!("#EXTINF:2.0,\nseg/{i}.ts\n"));
                }
                // 第 3 次刷新起宣告直播结束，让任务自然收尾
                if hit >= 2 {
                    m3u8.push_str("#EXT-X-ENDLIST\n");
                }
                (
                    [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                    m3u8,
                )
            }),
        )
        .route(
            "/seg/{idx}",
            get(
                |AxumPath(idx): AxumPath<String>, State(st): State<FromEndState>| async move {
                    let i: usize = idx.trim_end_matches(".ts").parse().unwrap();
                    st.fetched.lock().unwrap().push(i);
                    ([(header::CONTENT_TYPE, "video/mp2t")], st.segs[i].clone())
                },
            ),
        )
        .with_state(fe_state.clone());

    let fe_addr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, fe_router).await.unwrap();
        });
        addr
    });

    {
        let (service, mut events) = open_service(&db);
        service
            .configure(vec![Setting::ConfirmBeforeStart(true)])
            .expect("开启确认以便选择滑窗起点");
        let url = Url::parse(&format!("http://{fe_addr}/fromend.m3u8")).unwrap();
        let task = rt
            .block_on(service.paste(url.as_str(), &out, 1))
            .unwrap()
            .pop()
            .unwrap()
            .unwrap();
        let offer = rt.block_on(wait_offer(&mut events, task.id));
        assert!(matches!(
            offer,
            Offer::Confirm(solen_app::Recognized::Hls(_))
        ));

        service
            .choose(
                task.id,
                Answer::Hls {
                    preference: Preference::default(),
                    output: OutputKind::Mp4,
                    subtitles: SubtitleDelivery::default(),
                    audio_only: false,
                    clip: None,
                    live_options: LiveRecordOptions {
                        start: LiveStartMode::FromEnd { secs: 4 },
                        max_duration_secs: None,
                    },
                    folder: out.clone(),
                },
            )
            .unwrap();
        assert_eq!(rt.block_on(wait_ended(&mut events, task.id)), Status::Done);

        let fetched = fe_state.fetched.lock().unwrap().clone();
        assert!(
            !fetched.contains(&0) && !fetched.contains(&1) && !fetched.contains(&2),
            "FromEnd(4s) 不应拉取滑窗最前方的旧分片，实际拉取：{fetched:?}"
        );
        assert!(
            fetched.contains(&4) && fetched.contains(&5),
            "FromEnd(4s) 应回看并录下末尾 4 秒分片，实际拉取：{fetched:?}"
        );
        let done = service.task(task.id).unwrap();
        assert_eq!(
            done.spec.hls().unwrap().live_options.start,
            LiveStartMode::FromEnd { secs: 4 }
        );
        let mp4 = done.spec.outputs()[0];
        let probed = probe_media(mp4).expect("FromEnd 产出 MP4 应合法可播");
        assert!(probed.tracks.iter().any(|t| t.kind == StreamKind::Video));
        service.close().unwrap();
    }

    // 2. 测试「只下当前滑窗」（WindowStart + max_duration = 8s）并在录完 2 片（4s）后模拟应用关闭重启，验证重启后接着续录剩余 4s！
    #[derive(Clone)]
    struct RestartState {
        segs: Arc<Vec<Vec<u8>>>,
        phase_two: Arc<AtomicBool>,
        seg2_seen: Arc<Notify>,
    }
    let rs_state = RestartState {
        segs,
        phase_two: Arc::new(AtomicBool::new(false)),
        seg2_seen: Arc::new(Notify::new()),
    };
    let rs_router = Router::new()
        .route(
            "/dvr.m3u8",
            get(|State(st): State<RestartState>| async move {
                // 阶段 1 只放出 2 片（4s）；重启后阶段 2 放出 6 片（12s），验证 max_duration = 8s 仅续录到第 4 片即精准自动收尾！
                let count = if st.phase_two.load(Ordering::Acquire) {
                    6
                } else {
                    2
                };
                let mut m3u8 = String::from(
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n",
                );
                for i in 0..count {
                    m3u8.push_str(&format!("#EXTINF:2.0,\nseg/{i}.ts\n"));
                }
                (
                    [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                    m3u8,
                )
            }),
        )
        .route(
            "/seg/{idx}",
            get(
                |AxumPath(idx): AxumPath<String>, State(st): State<RestartState>| async move {
                    let i: usize = idx.trim_end_matches(".ts").parse().unwrap();
                    if i >= 1 {
                        st.seg2_seen.notify_waiters();
                    }
                    ([(header::CONTENT_TYPE, "video/mp2t")], st.segs[i].clone())
                },
            ),
        )
        .with_state(rs_state.clone());

    let rs_addr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, rs_router).await.unwrap();
        });
        addr
    });

    let dvr_task_id = {
        let (service, mut events) = open_service(&db);
        service
            .configure(vec![Setting::ConfirmBeforeStart(true)])
            .unwrap();
        let url = Url::parse(&format!("http://{rs_addr}/dvr.m3u8")).unwrap();
        let task = rt
            .block_on(service.paste(url.as_str(), &out, 2))
            .unwrap()
            .pop()
            .unwrap()
            .unwrap();
        let _ = rt.block_on(wait_offer(&mut events, task.id));
        service
            .choose(
                task.id,
                Answer::Hls {
                    preference: Preference::default(),
                    output: OutputKind::Mp4,
                    subtitles: SubtitleDelivery::default(),
                    audio_only: false,
                    clip: None,
                    // 「只下当前滑窗」建模为 WindowStart + max_duration = 8s
                    live_options: LiveRecordOptions::current_window(Duration::from_secs(8)),
                    folder: out.clone(),
                },
            )
            .unwrap();

        // 等前 2 片（4s）落盘后模拟应用关闭重启
        rt.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            loop {
                let ev = tokio::time::timeout_at(deadline, events.recv())
                    .await
                    .expect("等待前 2 片进度超时")
                    .expect("事件通道关闭");
                if let Event::Progress { id, progress } = ev
                    && id == task.id
                    && progress.segments.done >= 2
                {
                    break;
                }
            }
        });
        service.close().unwrap();
        task.id
    };

    // 模拟应用重新启动，开放阶段 2 后续分片，恢复并续录剩余 4s！
    rs_state.phase_two.store(true, Ordering::Release);
    {
        let (service, mut events) = open_service(&db);
        let restored = service.task(dvr_task_id).unwrap();
        assert_eq!(restored.status, Status::Paused);
        assert_eq!(
            restored.spec.hls().unwrap().live_options,
            LiveRecordOptions {
                start: LiveStartMode::WindowStart,
                max_duration_secs: Some(8),
            },
            "跨重启必须完整持久化 WindowStart + max_duration"
        );
        service.resume(dvr_task_id).unwrap();
        assert_eq!(
            rt.block_on(wait_ended(&mut events, dvr_task_id)),
            Status::Done
        );
        let done = service.task(dvr_task_id).unwrap();
        let mp4 = done.spec.outputs()[0];
        let probed = probe_media(mp4).expect("跨重启续录后产出 MP4 应完整可播");
        let dur_ms = probed.duration_us.unwrap_or(0) / 1000;
        assert!(
            (6_000..=10_000).contains(&dur_ms),
            "跨重启续录应累计录满约 8s（实际 {dur_ms}ms），既不提前误停也不无限超录"
        );
        service.close().unwrap();
    }
}

/// 场景 G-2：直播字幕轨中途 404 / 断流不连续时，主音视频轨零中断录完，`unrecorded_tails` 与 `MediaSummary::live_tails` 准确报告字幕缺口。
#[test]
fn hls_live_subtitle_gap_does_not_interrupt_av_and_reports_unrecorded_tail() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let db = dir.path().join("tasks.sqlite");

    let segs = Arc::new(fixture_ts_segments());

    #[derive(Clone)]
    struct SubGapState {
        segs: Arc<Vec<Vec<u8>>>,
        video_hits: Arc<AtomicUsize>,
        sub_hits: Arc<AtomicUsize>,
    }
    let state = SubGapState {
        segs,
        video_hits: Arc::new(AtomicUsize::new(0)),
        sub_hits: Arc::new(AtomicUsize::new(0)),
    };

    let router = Router::new()
        .route(
            "/master.m3u8",
            get(|| async {
                let body = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"Chinese\",LANGUAGE=\"zh\",DEFAULT=YES,AUTOSELECT=YES,URI=\"sub.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=1200000,RESOLUTION=640x360,SUBTITLES=\"subs\"
video.m3u8
";
                ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], body)
            }),
        )
        .route(
            "/video.m3u8",
            get(|State(st): State<SubGapState>| async move {
                let hit = st.video_hits.fetch_add(1, Ordering::SeqCst);
                let count = (hit + 2).min(5);
                let mut m3u8 = String::from(
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n",
                );
                for i in 0..count {
                    m3u8.push_str(&format!("#EXTINF:2.0,\nseg/{i}.ts\n"));
                }
                if hit >= 5 {
                    m3u8.push_str("#EXT-X-ENDLIST\n");
                }
                ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], m3u8)
            }),
        )
        .route(
            "/sub.m3u8",
            get(|State(st): State<SubGapState>| async move {
                let hit = st.sub_hits.fetch_add(1, Ordering::SeqCst);
                // 首次（probe）与第 2 次（录制启动）返回序号 10..11（其中 11 返回 404）；
                // 之后字幕源发生序号回退（MEDIA-SEQUENCE: 0 且与上次无重叠），连续 2 次即触发 TailCause::Broken 立即标记 unrecorded_tail，
                // 整个过程中视频轨完全不受影响！
                let body = if hit <= 1 {
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2.0,\nsub/10.vtt\n#EXTINF:2.0,\nsub/11.vtt\n"
                } else {
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2.0,\nsub/0.vtt\n"
                };
                ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], body)
            }),
        )
        .route(
            "/seg/{idx}",
            get(
                |AxumPath(idx): AxumPath<String>, State(st): State<SubGapState>| async move {
                    let i: usize = idx.trim_end_matches(".ts").parse().unwrap();
                    ([(header::CONTENT_TYPE, "video/mp2t")], st.segs[i].clone())
                },
            ),
        )
        .route(
            "/sub/{name}",
            get(|AxumPath(name): AxumPath<String>| async move {
                if name == "10.vtt" {
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "text/vtt")],
                        "WEBVTT\n\n00:00:00.000 --> 00:00:01.800\n你好直播\n",
                    )
                        .into_response()
                } else {
                    // 后续字幕分片 404
                    StatusCode::NOT_FOUND.into_response()
                }
            }),
        )
        .with_state(state);

    let addr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        addr
    });

    let (service, mut events) = open_service(&db);
    let url = Url::parse(&format!("http://{addr}/master.m3u8")).unwrap();
    let task = rt
        .block_on(service.paste(url.as_str(), &out, 1))
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    let offer = rt.block_on(wait_offer(&mut events, task.id));
    let Offer::Quality(probe) = offer else {
        panic!("含字幕轨的直播应停在画质/字幕选择");
    };
    let sub_choice = probe.master.as_ref().unwrap().subtitles[0].choice();
    service
        .choose(
            task.id,
            Answer::Hls {
                preference: Preference {
                    subtitles: Renditions::These(vec![sub_choice]),
                    ..Preference::default()
                },
                output: OutputKind::Matroska,
                subtitles: SubtitleDelivery::Embed,
                audio_only: false,
                clip: None,
                live_options: LiveRecordOptions {
                    start: LiveStartMode::WindowStart,
                    max_duration_secs: None,
                },
                folder: out.clone(),
            },
        )
        .unwrap();

    let mut saw_progress_tail = false;
    let mut saw_warning_tail = false;
    let status = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待字幕断流直播结束超时")
                .expect("事件通道关闭");
            match ev {
                Event::Progress { id, progress } if id == task.id => {
                    if progress.tracks.iter().any(|t| t.unrecorded_tail) {
                        saw_progress_tail = true;
                    }
                }
                Event::MediaWarning {
                    id,
                    warning: MediaWarning::LiveSubtitleGap { .. },
                } if id == task.id => {
                    saw_warning_tail = true;
                }
                Event::Ended { id, status, .. }
                    if id == task.id && !matches!(status, Status::Waiting(_)) =>
                {
                    return status;
                }
                _ => {}
            }
        }
    });

    assert_eq!(
        status,
        Status::Done,
        "直播字幕轨 404 与断流绝不能中断主音视频录制"
    );
    assert!(
        saw_progress_tail,
        "录制期间 Progress::tracks[*].unrecorded_tail 应实时变 true"
    );
    assert!(
        saw_warning_tail,
        "完成时应发出 Event::MediaWarning(LiveSubtitleGap)"
    );

    let done = service.task(task.id).unwrap();
    let media = done
        .result
        .as_ref()
        .and_then(|r| r.media.as_deref())
        .expect("应产出完整 MediaSummary");
    assert!(
        !media.live_tails.is_empty(),
        "MediaSummary::live_tails 应准确记录字幕缺口明细"
    );
    assert_eq!(media.live_tails[0].cause.as_deref(), Some("broken"));
    assert!(media.unpreserved.iter().any(|item| matches!(
        item,
        UnpreservedItem::LiveGap {
            unrecorded_subtitle_tails,
            ..
        } if *unrecorded_subtitle_tails >= 1
    )));
    // 核验主音视频 MKV 完整可播
    let mkv = done.spec.outputs()[0];
    let probed = probe_media(mkv).expect("产出 MKV 应合法可播");
    assert!(probed.tracks.iter().any(|t| t.kind == StreamKind::Video));
    assert!(probed.tracks.iter().any(|t| t.kind == StreamKind::Audio));

    service.close().unwrap();
}

/// 场景 G-3：HTTP-FLV 实时直播流断流自动重连 + 时间戳跳变自动切段 + 手动 `stop` 收尾 + 限速/自动关机不变量 + FFmpeg 逐段解码核验。
#[test]
fn http_flv_live_reconnect_split_stop_and_verify_all_segments_playable() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let db = dir.path().join("tasks.sqlite");

    // 构造 3 组 100% 真实 FFmpeg 可解码 H.264+AAC FLV 字节流
    let part1_stream = Arc::new(build_decodable_flv_bytes(dir.path(), 20_000, true));
    let part2_stream_a = Arc::new(build_decodable_flv_bytes(dir.path(), 40_000, true));
    // 时间戳回退到 5_000ms（不含 9 字节 FLV 头，直接拼接到同 TCP 连接后部以触发 TimestampJump 自动切段！）
    let part2_stream_jump = Arc::new(build_decodable_flv_bytes(dir.path(), 5_000, false));

    #[derive(Clone)]
    struct FlvServerState {
        conn_count: Arc<AtomicUsize>,
        part1: Arc<Vec<u8>>,
        part2_a: Arc<Vec<u8>>,
        part2_jump: Arc<Vec<u8>>,
        reconnected_ready: Arc<Notify>,
    }

    let flv_state = FlvServerState {
        conn_count: Arc::new(AtomicUsize::new(0)),
        part1: part1_stream,
        part2_a: part2_stream_a,
        part2_jump: part2_stream_jump,
        reconnected_ready: Arc::new(Notify::new()),
    };

    let router = Router::new()
        .route(
            "/live/room1.flv",
            get(|State(st): State<FlvServerState>| async move {
                let n = st.conn_count.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>(16);
                let st_bg = st.clone();
                tokio::spawn(async move {
                    if n == 0 {
                        // 第 1 次为 prepare 阶段 identify（Range/HEAD）或轻探测：给头部和完整数据即可
                        let _ = tx.send(Ok(st_bg.part1.as_ref().clone())).await;
                    } else if n == 1 {
                        // 第 2 次（若 identify 之外另做 probe）
                        let _ = tx.send(Ok(st_bg.part1.as_ref().clone())).await;
                    } else if n == 2 {
                        // 正式录制第 1 连接：推送完整第 1 段，随后主动关闭连接模拟网络/主播断流！
                        let _ = tx.send(Ok(st_bg.part1.as_ref().clone())).await;
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        // drop tx -> EOF 断流！
                    } else {
                        // 自动重连后的连接：推送第 2 段 + 时间戳回退触发自动切段为第 3 段，随后保持在线等待用户手动 stop！
                        let _ = tx.send(Ok(st_bg.part2_a.as_ref().clone())).await;
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        let _ = tx.send(Ok(st_bg.part2_jump.as_ref().clone())).await;
                        st_bg.reconnected_ready.notify_waiters();
                        // 持续保持在线直至客户端停止
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    }
                });
                let body = Body::from_stream(tokio_stream_from_rx(rx));
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "video/x-flv")
                    .body(body)
                    .unwrap()
            }),
        )
        .with_state(flv_state.clone());

    let addr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        addr
    });

    let (service, mut events) = open_service(&db);
    service
        .configure(vec![Setting::ConfirmBeforeStart(true)])
        .unwrap();
    let url = Url::parse(&format!("http://{addr}/live/room1.flv")).unwrap();
    let task = rt
        .block_on(service.paste(url.as_str(), &out, 1))
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();

    let offer = rt.block_on(wait_offer(&mut events, task.id));
    assert!(
        matches!(offer, Offer::Confirm(solen_app::Recognized::FlvLive(_))),
        "无固定长度的 video/x-flv 应自动识别为 HTTP-FLV 直播，实际：{offer:?}"
    );

    service
        .choose(
            task.id,
            Answer::FlvLive {
                container: FlvLiveContainer::Mp4,
                max_duration_secs: None,
                folder: out.clone(),
            },
        )
        .unwrap();

    // 等待自动断流重连成功并切出第 2+ 分段
    let mut saw_recording = false;
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待 HTTP-FLV 断流重连并切段超时")
                .expect("事件通道关闭");
            match ev {
                Event::FlvLiveProgress { id, progress } if id == task.id => {
                    if progress.stage == FlvLiveStage::Recording {
                        saw_recording = true;
                    }
                    if progress.completed_segments >= 2 {
                        break;
                    }
                }
                Event::Changed { task: changed } if changed.id == task.id => {
                    if changed.flv_segments.len() >= 2 {
                        break;
                    }
                }
                Event::Ended { id, status, .. }
                    if id == task.id && !matches!(status, Status::Waiting(_)) =>
                {
                    panic!("尚未手动停止，HTTP-FLV 任务不应提前结束：{status:?}");
                }
                _ => {}
            }
        }
    });
    assert!(saw_recording || flv_state.conn_count.load(Ordering::SeqCst) >= 3);

    // 验证直播不变量 1：HTTP-FLV 直播禁用单任务限速
    let limit_err = service.set_task_speed_limit(task.id, NonZeroU64::new(500_000));
    assert!(
        matches!(limit_err, Err(Error::InvalidInput(_))),
        "HTTP-FLV 直播必须禁用单任务限速，实际：{limit_err:?}"
    );

    // 验证直播不变量 2：存在进行中 HTTP-FLV 直播时严禁触发完成后自动关机
    let all_tasks = service.tasks().unwrap();
    let gate = evaluate_after_queue_gate(AfterQueueAction::Shutdown, true, false, &all_tasks, 0, 0);
    assert_eq!(
        gate,
        AfterQueueGate::Blocked(vec![AfterQueueBlockReason::ActiveLiveRecordings {
            count: 1
        }]),
        "进行中 HTTP-FLV 直播必须阻断自动关机"
    );

    // 手动触发「停止并写出」
    service.stop(task.id);
    assert_eq!(
        rt.block_on(wait_ended(&mut events, task.id)),
        Status::Done,
        "手动停止 HTTP-FLV 直播应安全收尾完成"
    );

    let done = service.task(task.id).unwrap();
    assert!(matches!(done.spec.kind, Kind::FlvLive(_)));
    assert!(
        done.flv_segments.len() >= 3,
        "断流重连 + 时间戳跳变切段 + 手动停止应产出 >=3 个分段，实际：{} ({:?})",
        done.flv_segments.len(),
        done.flv_segments
    );
    let media = done
        .result
        .as_ref()
        .and_then(|r| r.media.as_deref())
        .expect("应产出完整 MediaSummary");
    assert_eq!(media.live_segments.len(), done.flv_segments.len());

    // 逐一用 FFmpeg probe_media + verify_media_digest 解码核验每一段 100% 完整可播、零花屏损坏！
    for seg in &done.flv_segments {
        assert!(
            seg.path.is_file(),
            "分段文件必须存在：{}",
            seg.path.display()
        );
        let probed = probe_media(&seg.path)
            .unwrap_or_else(|e| panic!("分段 {} probe 失败：{e}", seg.path.display()));
        assert!(
            probed.tracks.iter().any(|t| t.kind == StreamKind::Video),
            "分段 {} 应含视频轨",
            seg.path.display()
        );
        assert!(
            probed.tracks.iter().any(|t| t.kind == StreamKind::Audio),
            "分段 {} 应含音频轨",
            seg.path.display()
        );
        let digest = verify_media_digest(&seg.path)
            .unwrap_or_else(|e| panic!("分段 {} 逐帧解码校验失败：{e}", seg.path.display()));
        assert!(
            digest
                .streams
                .iter()
                .any(|s| s.kind == StreamKind::Video && s.decoded_frames > 0),
            "分段 {} 应可解码出有效视频帧",
            seg.path.display()
        );
        assert!(
            digest
                .streams
                .iter()
                .any(|s| s.kind == StreamKind::Audio && s.decoded_frames > 0),
            "分段 {} 应可解码出有效音频帧",
            seg.path.display()
        );
    }

    // 验证「连同文件一起删除」能把全部 HTTP-FLV 分段一并清理干净
    let seg_paths: Vec<PathBuf> = done.flv_segments.iter().map(|s| s.path.clone()).collect();
    rt.block_on(service.delete_with_files(task.id))
        .unwrap()
        .unwrap();
    for p in &seg_paths {
        assert!(!p.exists(), "delete_files 应清理分段文件：{}", p.display());
    }

    service.close().unwrap();
}

/// 场景 G-4：HTTP-FLV 暂停保全已录分段 → 离线 `write_recorded` 直接定稿为单段主路径 MKV，验证暂停不丢进度且不覆盖。
#[test]
fn http_flv_pause_preserves_segment_and_write_recorded_finalizes_to_mkv() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let db = dir.path().join("tasks.sqlite");

    let stream_bytes = Arc::new(build_decodable_flv_bytes(dir.path(), 1_000, true));
    let conn_count = Arc::new(AtomicUsize::new(0));
    let state = (stream_bytes, conn_count);

    let router = Router::new()
        .route(
            "/live/pause.flv",
            get(
                |State((bytes, count)): State<(Arc<Vec<u8>>, Arc<AtomicUsize>)>| async move {
                    let n = count.fetch_add(1, Ordering::SeqCst);
                    let (tx, rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>(8);
                    tokio::spawn(async move {
                        let _ = tx.send(Ok(bytes.as_ref().clone())).await;
                        if n >= 2 {
                            // 保持推流在线等待用户暂停
                            tokio::time::sleep(Duration::from_secs(60)).await;
                        }
                    });
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "video/x-flv")
                        .body(Body::from_stream(tokio_stream_from_rx(rx)))
                        .unwrap()
                },
            ),
        )
        .with_state(state);

    let addr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        addr
    });

    let (service, mut events) = open_service(&db);
    service
        .configure(vec![Setting::ConfirmBeforeStart(true)])
        .unwrap();
    let url = Url::parse(&format!("http://{addr}/live/pause.flv")).unwrap();
    let task = rt
        .block_on(service.paste(url.as_str(), &out, 1))
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    let _ = rt.block_on(wait_offer(&mut events, task.id));
    service
        .choose(
            task.id,
            Answer::FlvLive {
                container: FlvLiveContainer::Matroska,
                max_duration_secs: None,
                folder: out.clone(),
            },
        )
        .unwrap();

    // 等录制收到有效字节后点击暂停
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待录制进度超时")
                .expect("事件通道关闭");
            if let Event::FlvLiveProgress { id, progress } = ev
                && id == task.id
                && progress.stage == FlvLiveStage::Recording
                && progress.bytes > 0
            {
                break;
            }
        }
    });
    service.pause(task.id);
    assert_eq!(
        rt.block_on(wait_ended(&mut events, task.id)),
        Status::Paused,
        "暂停 HTTP-FLV 应平稳转入 Paused"
    );
    let paused = service.task(task.id).unwrap();
    assert_eq!(
        paused.flv_segments.len(),
        1,
        "暂停前必须安全封尾当前正在录制的分段"
    );
    assert!(paused.flv_segments[0].path.is_file());

    // 离线调用 write_recorded 将已安全封尾的分段定稿为最终成品 MKV
    service.write_recorded(task.id).unwrap();
    assert_eq!(
        rt.block_on(wait_ended(&mut events, task.id)),
        Status::Done,
        "write_recorded 应成功结单"
    );
    let done = service.task(task.id).unwrap();
    let main_mkv = done.spec.outputs()[0];
    assert!(main_mkv.is_file(), "单段定稿应归并到主输出 MKV 路径");
    let probed = probe_media(main_mkv).expect("MKV 应合法可播");
    assert!(probed.tracks.iter().any(|t| t.kind == StreamKind::Video));

    service.close().unwrap();
}

/// 场景 G-5：HTTP-FLV 录制中途编码参数变更（`CodecChanged`）自动无缝切段，且 `discard` 彻底清理工作目录与全部分段。
#[test]
fn http_flv_codec_change_splits_segment_and_discard_cleans_all_files() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let db = dir.path().join("tasks.sqlite");

    // 构造第 1 批正常 H.264+AAC 流，再拼接一个不同 AVCC 的 Sequence Header（触发 CodecChanged 自动切段）+ 第 2 批帧
    let base_part = build_decodable_flv_bytes(dir.path(), 1_000, true);
    let mut second_part = build_decodable_flv_bytes(dir.path(), 3_000, false);
    // 在 second_part 第一个 Tag（视频 Sequence Header，tag_type == 9）尾部追加 1 字节填充以改变 extradata 指纹，触发 CodecChanged
    // Tag 格式：4B prev_size + 1B type(9) + 3B len + 4B ts + 3B stream_id + payload
    if second_part.len() > 15 && second_part[4] == 9 {
        let orig_len = ((second_part[5] as usize) << 16)
            | ((second_part[6] as usize) << 8)
            | (second_part[7] as usize);
        let new_len = orig_len + 1;
        second_part[5] = ((new_len >> 16) & 0xFF) as u8;
        second_part[6] = ((new_len >> 8) & 0xFF) as u8;
        second_part[7] = (new_len & 0xFF) as u8;
        second_part.insert(15 + orig_len, 0x00);
    }

    #[derive(Clone)]
    struct CodecSwitchState {
        part0: Arc<Vec<u8>>,
        part1: Arc<Vec<u8>>,
        count: Arc<AtomicUsize>,
    }

    let state = CodecSwitchState {
        part0: Arc::new(base_part),
        part1: Arc::new(second_part),
        count: Arc::new(AtomicUsize::new(0)),
    };
    let router = Router::new()
        .route(
            "/live/codec-switch.flv",
            get(|State(st): State<CodecSwitchState>| async move {
                let n = st.count.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>(8);
                tokio::spawn(async move {
                    let _ = tx.send(Ok(st.part0.as_ref().clone())).await;
                    if n >= 2 {
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        let _ = tx.send(Ok(st.part1.as_ref().clone())).await;
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    }
                });
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "video/x-flv")
                    .body(Body::from_stream(tokio_stream_from_rx(rx)))
                    .unwrap()
            }),
        )
        .with_state(state);

    let addr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        addr
    });

    let (service, mut events) = open_service(&db);
    let url = Url::parse(&format!("http://{addr}/live/codec-switch.flv")).unwrap();
    // 关闭开始前确认，验证无歧义 HTTP-FLV 直播自动直录
    service
        .configure(vec![Setting::ConfirmBeforeStart(false)])
        .unwrap();
    let task = rt
        .block_on(service.paste(url.as_str(), &out, 1))
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();

    // 等待编码参数变更自动切出第 1 段并落库
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待 CodecChanged 自动切段超时")
                .expect("事件通道关闭");
            if let Event::Changed { task: changed } = ev
                && changed.id == task.id
                && !changed.flv_segments.is_empty()
            {
                assert_eq!(
                    changed.flv_segments[0].split_reason.as_deref(),
                    Some("codec-changed")
                );
                break;
            }
        }
    });

    // 暂停后放弃任务，核验所有已录分段文件与工作目录均被彻底清理
    service.pause(task.id);
    assert_eq!(
        rt.block_on(wait_ended(&mut events, task.id)),
        Status::Paused
    );
    let paused = service.task(task.id).unwrap();
    assert!(!paused.flv_segments.is_empty());
    let work_dir = paused.work_dir.clone().unwrap();
    let seg_paths: Vec<PathBuf> = paused.flv_segments.iter().map(|s| s.path.clone()).collect();
    assert!(seg_paths.iter().all(|p| p.is_file()));

    let leftovers = rt.block_on(service.discard(task.id)).unwrap().unwrap();
    assert!(leftovers.is_empty());
    assert!(!work_dir.exists(), "discard 应清理工作目录");
    for p in &seg_paths {
        assert!(!p.exists(), "discard 应清理已录分段：{}", p.display());
    }
    assert!(service.task(task.id).is_err());

    service.close().unwrap();
}

/// 场景 G-6（安全防覆盖与误删回归）：`overwrite = false` 时若主路径已存在用户的无关文件，
/// 单段 HTTP-FLV 绝不覆盖该文件；后续 `delete_with_files` 仅删任务自身分段，用户旧文件完好无损。
#[test]
fn http_flv_delete_with_files_preserves_preexisting_user_file() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let db = dir.path().join("tasks.sqlite");

    let stream_bytes = Arc::new(build_decodable_flv_bytes(dir.path(), 1_000, true));
    let conn_count = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route(
            "/live/protected.flv",
            get(
                |State((bytes, count)): State<(Arc<Vec<u8>>, Arc<AtomicUsize>)>| async move {
                    let n = count.fetch_add(1, Ordering::SeqCst);
                    let (tx, rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>(8);
                    tokio::spawn(async move {
                        let _ = tx.send(Ok(bytes.as_ref().clone())).await;
                        if n >= 2 {
                            tokio::time::sleep(Duration::from_secs(60)).await;
                        }
                    });
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "video/x-flv")
                        .body(Body::from_stream(tokio_stream_from_rx(rx)))
                        .unwrap()
                },
            ),
        )
        .with_state((stream_bytes, conn_count));

    let addr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        addr
    });

    let (service, mut events) = open_service(&db);
    service
        .configure(vec![Setting::ConfirmBeforeStart(false)])
        .unwrap();
    let url = Url::parse(&format!("http://{addr}/live/protected.flv")).unwrap();
    let task = rt
        .block_on(service.paste(url.as_str(), &out, 1))
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();

    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待录制进度超时")
                .expect("事件通道关闭");
            if let Event::FlvLiveProgress { id, progress } = ev
                && id == task.id
                && progress.stage == FlvLiveStage::Recording
                && progress.bytes > 0
            {
                break;
            }
        }
    });

    // 在录制中、收尾前，模拟用户在任务的 spec.path 位置放入了自己的重要文件
    let live_task = service.task(task.id).unwrap();
    let spec_path = live_task.spec.flv_live().unwrap().path.clone();
    std::fs::write(&spec_path, b"user-important-file-do-not-touch").unwrap();

    service.stop(task.id);
    assert_eq!(rt.block_on(wait_ended(&mut events, task.id)), Status::Done);
    let done = service.task(task.id).unwrap();
    assert_eq!(done.flv_segments.len(), 1);
    let seg_path = done.flv_segments[0].path.clone();
    assert_ne!(
        seg_path, spec_path,
        "overwrite=false 时单段绝不能覆盖主路径已有的用户文件"
    );
    assert!(seg_path.is_file());
    assert_eq!(
        std::fs::read(&spec_path).unwrap(),
        b"user-important-file-do-not-touch"
    );

    rt.block_on(service.delete_with_files(task.id))
        .unwrap()
        .unwrap();
    assert!(!seg_path.exists(), "任务自身分段应被删除");
    assert_eq!(
        std::fs::read(&spec_path).unwrap(),
        b"user-important-file-do-not-touch",
        "delete_with_files 绝不能误删 spec.path 处用户的无关文件"
    );

    service.close().unwrap();
}

fn tokio_stream_from_rx(
    rx: mpsc::Receiver<Result<Vec<u8>, std::io::Error>>,
) -> impl futures_util::Stream<Item = Result<Vec<u8>, std::io::Error>> {
    futures_util::stream::unfold(rx, |mut rx| async move {
        let item = rx.recv().await?;
        Some((item, rx))
    })
}

#[test]
fn cmdk_probe_paste_video_recognizes_http_flv_live_and_previews_output() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let db = dir.path().join("tasks.sqlite");

    let flv_bytes = Arc::new(build_decodable_flv_bytes(dir.path(), 0, true));
    let flv_for_route = flv_bytes.clone();
    let router = Router::new().route(
        "/live/cmdk_room.flv",
        get(move || {
            let bytes = flv_for_route.clone();
            async move {
                let (tx, rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
                tokio::spawn(async move {
                    let _ = tx.send(Ok(bytes.as_ref().clone())).await;
                });
                let body = Body::from_stream(tokio_stream_from_rx(rx));
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "video/x-flv")
                    .body(body)
                    .unwrap()
            }
        }),
    );

    let addr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        addr
    });

    let (service, _events) = open_service(&db);
    let url = format!("http://{addr}/live/cmdk_room.flv");
    let probed = rt
        .block_on(service.probe_paste_video(&url, None))
        .unwrap()
        .unwrap();
    assert!(
        service.tasks().unwrap().is_empty(),
        "⌘K HTTP-FLV 探测在确认前必须零数据库写入"
    );
    let solen_app::PasteVideoProbe::Ready(preview) = probed else {
        panic!("HTTP-FLV 实时直播流应返回 PasteVideoProbe::Ready");
    };
    assert!(
        matches!(
            preview.offer,
            solen_app::Offer::Confirm(solen_app::Recognized::FlvLive(_))
        ),
        "应识别为 Recognized::FlvLive 而非普通静态文件: {:?}",
        preview.offer
    );
    let out_preview = service
        .preview_probed_output(
            &preview,
            &Answer::FlvLive {
                container: FlvLiveContainer::Matroska,
                max_duration_secs: Some(1800),
                folder: out,
            },
            Some("cmdk_live_capture"),
        )
        .unwrap();
    assert_eq!(out_preview.stem, "cmdk_live_capture");
    assert_eq!(out_preview.suffix, ".mkv");

    service.close().unwrap();
}
