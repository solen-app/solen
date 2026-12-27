//! `solen#66` 场景 J（独立后台有损硬件转码队列、组件缺失、磁盘不足、断电重启零流量重试）与直播预约端到端集成测试。

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use solen_app::toolbox::{ConflictPolicy, StreamKind};
use solen_app::transcode::probe::discover_system_ffmpeg;
use solen_app::{
    AfterQueueAction, Event, LiveReservationStatus, NewLiveReservation, NewTranscodeRequest,
    Service, Store, TargetVideoCodec, TorrentNetwork, TranscodeConfig, TranscodeEngineMode,
    TranscodeJob, TranscodeJobId, TranscodeJobStatus, TranscodePreset,
};
use solen_toolbox::probe_media;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

fn test_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("app-transcode")
        .join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture_ts() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/media/ts_a/seg0.ts")
        .canonicalize()
        .expect("测试媒体样本存在")
}

fn open_service(store_path: &Path) -> (Service, mpsc::UnboundedReceiver<Event>) {
    Service::new(
        Store::open(store_path).unwrap(),
        NonZeroUsize::new(2).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        solen_app::PluginConfig::without_plugins(std::env::temp_dir().join("solen-no-plugins")),
    )
    .unwrap()
}

async fn wait_transcode_terminal(
    events: &mut mpsc::UnboundedReceiver<Event>,
    handle: &solen_app::Handle,
    id: TranscodeJobId,
) -> TranscodeJob {
    if let Ok(Some(job)) = handle.transcode_get(id)
        && job.status.is_terminal()
    {
        return job;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("等待后台转码作业终态超时")
            .expect("事件通道提前关闭");
        if let Event::TranscodeChanged(job) = ev
            && job.id == id
            && job.status.is_terminal()
            && let Ok(Some(latest)) = handle.transcode_get(id)
            && latest.status.is_terminal()
            && latest.attempts == job.attempts
        {
            return latest;
        }
    }
}

/// 生成场景 J 要求的 12 秒 300 帧（25fps）双音轨（400 Hz 英文 + 800 Hz 中文）MKV 测试样本。
fn generate_scenario_j_sample(ffmpeg: &Path, out_mkv: &Path) {
    let status = std::process::Command::new(ffmpeg)
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25:duration=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=400:sample_rate=48000:duration=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=800:sample_rate=48000:duration=12",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-map",
            "2:a:0",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "25",
            "-b:v",
            "900k",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:1",
            "language=zho",
        ])
        .arg(out_mkv)
        .status()
        .expect("生成场景 J 样本调用 ffmpeg 失败");
    assert!(status.success(), "生成场景 J 12 秒双音轨样本失败");
}

#[test]
fn scenario_j_real_media_transcode_presets_and_size_limit() {
    let Some(ffmpeg) = discover_system_ffmpeg() else {
        // 无本机 ffmpeg 的极简环境跳过外部编码实跑，由下方确定性测试覆盖队列/恢复/预算契约
        return;
    };

    let dir = test_dir("scenario_j");
    let sample_mkv = dir.join("dual_12s_300f.mkv");
    generate_scenario_j_sample(&ffmpeg, &sample_mkv);
    let source_sha_before = solen_toolbox::safety::sha256_file(&sample_mkv).unwrap();

    let rt = Runtime::new().unwrap();
    let (service, mut events) = open_service(&dir.join("tasks.sqlite"));
    let handle = (*service).clone();

    // 绑定本机 FFmpeg，降低最小磁盘余量阈值以适应容器/小盘环境
    let cfg = TranscodeConfig {
        engine_mode: TranscodeEngineMode::CustomPath,
        custom_ffmpeg_path: Some(ffmpeg),
        component_manifest_url: None,
        max_concurrent: 1,
        min_free_bytes: 16 * 1024 * 1024,
        prefer_hw_accel: true,
    };
    handle.set_transcode_config(cfg).unwrap();

    rt.block_on(async {
        let env = handle.transcode_probe_env().await.unwrap().unwrap();
        assert!(env.active_ffmpeg.is_some());

        // 1. 兼容播放（MP4 H.264 + AAC）：保留双音轨、原件 SHA-256 严格不变
        let j_compat = handle
            .transcode_enqueue(NewTranscodeRequest {
                source_task_id: None,
                source_path: sample_mkv.clone(),
                preset: TranscodePreset::CompatibleMp4,
                output_dir: Some(dir.clone()),
                output_name: Some("compat_out.mp4".to_owned()),
                conflict: ConflictPolicy::Fail,
                prefer_hw_accel: Some(true),
            })
            .unwrap();
        let done_compat = wait_transcode_terminal(&mut events, &handle, j_compat.id).await;
        assert_eq!(
            done_compat.status,
            TranscodeJobStatus::Done,
            "{done_compat:?}"
        );
        let compat_path = done_compat.final_path.as_ref().unwrap();
        let compat_probe = probe_media(compat_path).unwrap();
        assert_eq!(
            compat_probe
                .tracks
                .iter()
                .filter(|t| t.kind == StreamKind::Audio)
                .count(),
            2,
            "兼容播放预设必须保留全部双音轨"
        );

        // 2. 限制目标文件大小（上限 650 KiB）：实际成品必须严格 <= 上限且保留双音轨
        let limit_bytes = 650 * 1024;
        let j_size = handle
            .transcode_enqueue(NewTranscodeRequest {
                source_task_id: None,
                source_path: sample_mkv.clone(),
                preset: TranscodePreset::TargetSize {
                    max_bytes: limit_bytes,
                    codec: TargetVideoCodec::H264,
                },
                output_dir: Some(dir.clone()),
                output_name: Some("sized_out.mp4".to_owned()),
                conflict: ConflictPolicy::Fail,
                prefer_hw_accel: Some(false),
            })
            .unwrap();
        let done_size = wait_transcode_terminal(&mut events, &handle, j_size.id).await;
        assert_eq!(done_size.status, TranscodeJobStatus::Done, "{done_size:?}");
        let actual_size = done_size.output_bytes.unwrap();
        assert!(
            actual_size <= limit_bytes,
            "限制大小输出 {actual_size} 不得超过声明上限 {limit_bytes}"
        );
        let sized_probe = probe_media(done_size.final_path.as_ref().unwrap()).unwrap();
        assert_eq!(
            sized_probe
                .tracks
                .iter()
                .filter(|t| t.kind == StreamKind::Audio)
                .count(),
            2
        );

        // 3. 限制目标文件大小物理不可行（150 KiB 压 12 秒双音轨）：严禁标为成功，必须报 target-size-impossible
        let j_impossible = handle
            .transcode_enqueue(NewTranscodeRequest {
                source_task_id: None,
                source_path: sample_mkv.clone(),
                preset: TranscodePreset::TargetSize {
                    max_bytes: 150 * 1024,
                    codec: TargetVideoCodec::H264,
                },
                output_dir: Some(dir.clone()),
                output_name: Some("never.mp4".to_owned()),
                conflict: ConflictPolicy::Fail,
                prefer_hw_accel: Some(false),
            })
            .unwrap();
        let failed_size = wait_transcode_terminal(&mut events, &handle, j_impossible.id).await;
        assert_eq!(failed_size.status, TranscodeJobStatus::Failed);
        assert_eq!(
            failed_size.error_kind.as_deref(),
            Some("target-size-impossible")
        );
        assert!(!dir.join("never.mp4").exists());

        // 4. 节省空间（HEVC hvc1）与导出 MP3（192 kbps）
        let j_hevc = handle
            .transcode_enqueue(NewTranscodeRequest {
                source_task_id: None,
                source_path: sample_mkv.clone(),
                preset: TranscodePreset::CompactHevc,
                output_dir: Some(dir.clone()),
                output_name: Some("compact_hevc.mp4".to_owned()),
                conflict: ConflictPolicy::Fail,
                prefer_hw_accel: Some(true),
            })
            .unwrap();
        let done_hevc = wait_transcode_terminal(&mut events, &handle, j_hevc.id).await;
        assert_eq!(done_hevc.status, TranscodeJobStatus::Done, "{done_hevc:?}");
        let hevc_probe = probe_media(done_hevc.final_path.as_ref().unwrap()).unwrap();
        assert_eq!(
            hevc_probe
                .tracks
                .iter()
                .filter(|t| t.kind == StreamKind::Audio)
                .count(),
            2
        );

        let j_mp3 = handle
            .transcode_enqueue(NewTranscodeRequest {
                source_task_id: None,
                source_path: sample_mkv.clone(),
                preset: TranscodePreset::ExportMp3 {
                    bitrate_kbps: 192,
                    audio_stream_index: None,
                },
                output_dir: Some(dir.clone()),
                output_name: Some("exported.mp3".to_owned()),
                conflict: ConflictPolicy::Fail,
                prefer_hw_accel: None,
            })
            .unwrap();
        let done_mp3 = wait_transcode_terminal(&mut events, &handle, j_mp3.id).await;
        assert_eq!(done_mp3.status, TranscodeJobStatus::Done, "{done_mp3:?}");
        let mp3_probe = probe_media(done_mp3.final_path.as_ref().unwrap()).unwrap();
        assert!(mp3_probe.tracks.iter().any(|t| t.kind == StreamKind::Audio));

        // 5. 移除单条历史记录与清空已结束作业
        assert!(handle.transcode_remove(j_mp3.id).unwrap());
        assert!(handle.transcode_get(j_mp3.id).unwrap().is_none());
        let cleared = handle.transcode_clear_finished().unwrap();
        assert!(cleared >= 3);
        assert!(handle.transcode_list().unwrap().is_empty());
    });

    // 原件 SHA-256 在四轮有损操作后严格分毫不差
    let source_sha_after = solen_toolbox::safety::sha256_file(&sample_mkv).unwrap();
    assert_eq!(source_sha_before, source_sha_after);
    service.close().unwrap();
}

#[test]
fn transcode_missing_component_disk_full_and_power_loss_retry() {
    let dir = test_dir("faults_and_recovery");
    let db_path = dir.join("tasks.sqlite");
    let src = dir.join("sample.ts");
    std::fs::copy(fixture_ts(), &src).unwrap();
    let src_sha = solen_toolbox::safety::sha256_file(&src).unwrap();

    let rt = Runtime::new().unwrap();
    let (service, mut events) = open_service(&db_path);
    let handle = (*service).clone();

    rt.block_on(async {
        // 1. 强制组件模式但未安装官方组件：返回明确 component-missing 且原件不受影响
        handle
            .set_transcode_config(TranscodeConfig {
                engine_mode: TranscodeEngineMode::Component,
                custom_ffmpeg_path: None,
                component_manifest_url: None,
                max_concurrent: 1,
                min_free_bytes: 1024,
                prefer_hw_accel: true,
            })
            .unwrap();
        // 启用全部完成后关机动作：转码失败后应自动触发拦截取消关机
        handle.set_after_queue_action(AfterQueueAction::Shutdown);

        let j_missing = handle
            .transcode_enqueue(NewTranscodeRequest {
                source_task_id: None,
                source_path: src.clone(),
                preset: TranscodePreset::CompatibleMp4,
                output_dir: Some(dir.clone()),
                output_name: None,
                conflict: ConflictPolicy::AutoNumber,
                prefer_hw_accel: None,
            })
            .unwrap();
        let failed = wait_transcode_terminal(&mut events, &handle, j_missing.id).await;
        assert_eq!(failed.status, TranscodeJobStatus::Failed);
        assert_eq!(failed.error_kind.as_deref(), Some("component-missing"));
        // 审查回归：对已失败的历史作业再次取消必须返回 false，不重发失败事件
        assert!(!handle.transcode_cancel(j_missing.id).unwrap());
        // 审查回归：入队时即拦截非法 output_name（路径穿越）与目录输入
        assert!(
            handle
                .transcode_enqueue(NewTranscodeRequest {
                    source_task_id: None,
                    source_path: src.clone(),
                    preset: TranscodePreset::CompatibleMp4,
                    output_dir: Some(dir.clone()),
                    output_name: Some("../escape.mp4".to_owned()),
                    conflict: ConflictPolicy::Fail,
                    prefer_hw_accel: None,
                })
                .is_err()
        );
        assert!(
            handle
                .transcode_enqueue(NewTranscodeRequest {
                    source_task_id: None,
                    source_path: dir.clone(),
                    preset: TranscodePreset::CompatibleMp4,
                    output_dir: None,
                    output_name: None,
                    conflict: ConflictPolicy::Fail,
                    prefer_hw_accel: None,
                })
                .is_err()
        );

        // 2. 若本机有 ffmpeg，进一步验证磁盘余量不足保护（min_free_bytes 超大）
        if let Some(ffmpeg) = discover_system_ffmpeg() {
            handle
                .set_transcode_config(TranscodeConfig {
                    engine_mode: TranscodeEngineMode::CustomPath,
                    custom_ffmpeg_path: Some(ffmpeg),
                    component_manifest_url: None,
                    max_concurrent: 1,
                    min_free_bytes: u64::MAX / 4,
                    prefer_hw_accel: false,
                })
                .unwrap();
            let retried = handle.transcode_retry(j_missing.id).unwrap();
            assert_eq!(retried.status, TranscodeJobStatus::Queued);
            let disk_fail = wait_transcode_terminal(&mut events, &handle, j_missing.id).await;
            assert_eq!(disk_fail.status, TranscodeJobStatus::Failed);
            assert_eq!(
                disk_fail.error_kind.as_deref(),
                Some("insufficient-disk-space")
            );
        }
    });

    service.close().unwrap();
    drop(events);
    drop(handle);
    drop(service);

    // 3. 模拟断电崩溃：直接将库中一条记录置为 running，再重启 Service 验证自动恢复为 failed 并可重试
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE transcode_job SET status = 'running', stage = 'encoding', error_kind = NULL, error = NULL",
            [],
        )
        .unwrap();
    }

    let (reopened, mut events2) = open_service(&db_path);
    let handle2 = (*reopened).clone();
    let recovered = handle2.transcode_list().unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].status, TranscodeJobStatus::Failed);
    assert_eq!(recovered[0].error_kind.as_deref(), Some("interrupted"));

    // 若本机有 ffmpeg，放开磁盘预留后一键重试（零源下载流量）成功完成
    if let Some(ffmpeg) = discover_system_ffmpeg() {
        handle2
            .set_transcode_config(TranscodeConfig {
                engine_mode: TranscodeEngineMode::CustomPath,
                custom_ffmpeg_path: Some(ffmpeg),
                component_manifest_url: None,
                max_concurrent: 1,
                min_free_bytes: 16 * 1024 * 1024,
                prefer_hw_accel: false,
            })
            .unwrap();
        let retried = handle2.transcode_retry(recovered[0].id).unwrap();
        assert_eq!(retried.status, TranscodeJobStatus::Queued);
        let done = rt.block_on(wait_transcode_terminal(&mut events2, &handle2, retried.id));
        assert_eq!(done.status, TranscodeJobStatus::Done, "{done:?}");
    }

    assert_eq!(solen_toolbox::safety::sha256_file(&src).unwrap(), src_sha);

    // 4. 组件坏包安装拒收、回退（未安装报错）与卸载幂等
    let bad_archive = dir.join("bad-component.zip");
    std::fs::write(&bad_archive, b"not-a-valid-zip").unwrap();
    let bad_spec = solen_app::transcode::component::ComponentInstallSpec {
        version: "0.0.1".to_owned(),
        asset_name: "bad-component.zip".to_owned(),
        archive_path: bad_archive,
        signature_text: "invalid-signature".to_owned(),
        public_key: "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3".to_owned(),
        expected_sha256: "0000000000000000000000000000000000000000000000000000000000000000"
            .to_owned(),
        source_url: None,
    };
    assert!(
        rt.block_on(handle2.transcode_install_component_archive(bad_spec))
            .unwrap()
            .is_err()
    );
    assert!(
        rt.block_on(handle2.transcode_rollback_component())
            .unwrap()
            .is_err()
    );
    rt.block_on(handle2.transcode_uninstall_component())
        .unwrap()
        .unwrap();
    reopened.close().unwrap();
}

#[test]
fn live_reservation_polls_until_online_records_and_stops_on_schedule() {
    let dir = test_dir("live_reservation");
    let ts_bytes = Arc::new(std::fs::read(fixture_ts()).unwrap());
    let hits = Arc::new(AtomicUsize::new(0));

    let rt = Runtime::new().unwrap();
    let addr = rt.block_on(async {
        let hits_for_pl = Arc::clone(&hits);
        let ts_for_seg = Arc::clone(&ts_bytes);
        let app = Router::new()
            .route(
                "/live.m3u8",
                get(move || {
                    let count = hits_for_pl.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if count < 1 {
                            (StatusCode::NOT_FOUND, "offline").into_response()
                        } else {
                            let seq = count - 1;
                            let body = format!(
                                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:{seq}\n#EXTINF:1.0,\n/seg.ts\n"
                            );
                            (StatusCode::OK, body).into_response()
                        }
                    }
                }),
            )
            .route(
                "/seg.ts",
                get(move || {
                    let data = Arc::clone(&ts_for_seg);
                    async move { (StatusCode::OK, (*data).clone()) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let (service, mut events) = open_service(&dir.join("tasks.sqlite"));
    let handle = (*service).clone();

    let now = jiff::Timestamp::now().as_second();
    // 1. 未来预约：保持 Waiting，取消与删除生效
    let future = handle
        .live_reservation_create(NewLiveReservation {
            title: "未来场次".to_owned(),
            url: format!("http://{addr}/live.m3u8"),
            headers: Vec::new(),
            folder: Some(dir.clone()),
            start_at: now + 3600,
            end_at: Some(now + 7200),
            segment_minutes: Some(30),
            poll_interval_secs: 30,
            max_wait_minutes: 60,
            postprocess_preset_id: None,
        })
        .unwrap();
    assert_eq!(future.status, LiveReservationStatus::Waiting);
    let cancelled = handle.live_reservation_cancel(future.id).unwrap().unwrap();
    assert_eq!(cancelled.status, LiveReservationStatus::Cancelled);
    assert!(handle.live_reservation_remove(future.id).unwrap());
    assert!(handle.live_reservation_get(future.id).unwrap().is_none());

    // 1b. 非法直播预约参数与非法请求头校验
    assert!(
        handle
            .live_reservation_create(NewLiveReservation {
                title: String::new(),
                url: format!("http://{addr}/live.m3u8"),
                headers: vec![("Bad\r\nHeader".to_owned(), "v".to_owned())],
                folder: Some(dir.clone()),
                start_at: now,
                end_at: None,
                segment_minutes: None,
                poll_interval_secs: 10,
                max_wait_minutes: 10,
                postprocess_preset_id: None,
            })
            .is_err()
    );
    assert!(
        handle
            .live_reservation_create(NewLiveReservation {
                title: String::new(),
                url: "ftp://example.com/live.m3u8".to_owned(),
                headers: Vec::new(),
                folder: Some(dir.clone()),
                start_at: now,
                end_at: None,
                segment_minutes: None,
                poll_interval_secs: 10,
                max_wait_minutes: 10,
                postprocess_preset_id: None,
            })
            .is_err()
    );
    assert!(
        handle
            .live_reservation_create(NewLiveReservation {
                title: String::new(),
                url: format!("http://{addr}/live.m3u8"),
                headers: Vec::new(),
                folder: Some(dir.clone()),
                start_at: now + 100,
                end_at: Some(now + 50),
                segment_minutes: None,
                poll_interval_secs: 10,
                max_wait_minutes: 10,
                postprocess_preset_id: None,
            })
            .is_err()
    );

    // 2. 直播预约遇到点播地址（带 EXT-X-ENDLIST）：自动识别为非直播并标为 Failed，绝不循环重下
    let vod_addr = rt.block_on(async {
        let ts_for_vod = Arc::clone(&ts_bytes);
        let app = Router::new()
            .route(
                "/vod.m3u8",
                get(|| async {
                    (
                        StatusCode::OK,
                        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.0,\n/seg.ts\n#EXT-X-ENDLIST\n",
                    )
                }),
            )
            .route(
                "/seg.ts",
                get(move || {
                    let data = Arc::clone(&ts_for_vod);
                    async move { (StatusCode::OK, (*data).clone()) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });
    let vod_res = handle
        .live_reservation_create(NewLiveReservation {
            title: "误填点播".to_owned(),
            url: format!("http://{vod_addr}/vod.m3u8"),
            headers: Vec::new(),
            folder: Some(dir.clone()),
            start_at: now,
            end_at: Some(now + 30),
            segment_minutes: None,
            poll_interval_secs: 1,
            max_wait_minutes: 5,
            postprocess_preset_id: None,
        })
        .unwrap();
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待点播预约拒收超时")
                .expect("事件通道关闭");
            if let Event::LiveReservationChanged(res) = ev
                && res.id == vod_res.id
                && res.status == LiveReservationStatus::Failed
            {
                assert!(res.recorded_task_ids.is_empty());
                break;
            }
        }
    });

    // 3. 立即预约（首次 404 → 下轮探测上线自动开录 → 到达 end_at 自动优雅停录收尾）
    let active = handle
        .live_reservation_create(NewLiveReservation {
            title: "实测开播场次".to_owned(),
            url: format!("http://{addr}/live.m3u8"),
            headers: Vec::new(),
            folder: Some(dir.clone()),
            start_at: now,
            end_at: Some(now + 6),
            segment_minutes: None,
            poll_interval_secs: 1,
            max_wait_minutes: 5,
            postprocess_preset_id: None,
        })
        .unwrap();
    assert_eq!(active.status, LiveReservationStatus::Polling);

    rt.block_on(async {
        let mut saw_recording = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待直播预约自动开录与收尾超时")
                .expect("事件通道关闭");
            if let Event::LiveReservationChanged(res) = ev
                && res.id == active.id
            {
                if res.status == LiveReservationStatus::Recording {
                    saw_recording = true;
                    assert_eq!(res.recorded_task_ids.len(), 1);
                }
                if res.status == LiveReservationStatus::Done {
                    assert!(saw_recording, "预约必须在收尾前进入过 Recording 状态");
                    assert_eq!(res.recorded_task_ids.len(), 1);
                    break;
                }
            }
        }
    });

    service.close().unwrap();
}

#[test]
fn live_reservation_handles_manual_pause_without_restarting() {
    let dir = test_dir("live_reservation_edge");
    let ts_bytes = Arc::new(std::fs::read(fixture_ts()).unwrap());

    let rt = Runtime::new().unwrap();
    let addr = rt.block_on(async {
        let ts_for_seg = Arc::clone(&ts_bytes);
        let app = Router::new()
            .route(
                "/live.m3u8",
                get(|| async {
                    let body = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2.0,\n/seg.ts\n#EXTINF:2.0,\n/seg.ts\n";
                    (
                        StatusCode::OK,
                        [("content-type", "application/vnd.apple.mpegurl")],
                        body,
                    )
                        .into_response()
                }),
            )
            .route(
                "/seg.ts",
                get(move || {
                    let body = Arc::clone(&ts_for_seg);
                    async move {
                        (
                            StatusCode::OK,
                            [("content-type", "video/mp2t")],
                            body.as_ref().clone(),
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    });

    let (service, mut events) = open_service(&dir.join("solen.db"));
    let handle = (*service).clone();
    let save_dir = dir.join("out");
    std::fs::create_dir_all(&save_dir).unwrap();
    let now = jiff::Timestamp::now().as_second();

    // 预约进入 Recording 后用户手动暂停录制任务：预约应收口为 Cancelled 且不重新开录
    let live_res = handle
        .live_reservation_create(NewLiveReservation {
            title: "手动暂停收口测试".to_owned(),
            url: format!("http://{addr}/live.m3u8"),
            headers: Vec::new(),
            folder: Some(save_dir),
            start_at: now,
            end_at: Some(now + 120),
            segment_minutes: None,
            poll_interval_secs: 1,
            max_wait_minutes: 5,
            postprocess_preset_id: None,
        })
        .unwrap();

    rt.block_on(async {
        let mut paused_once = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待手动暂停收口超时")
                .expect("事件通道关闭");
            if let Event::LiveReservationChanged(res) = ev
                && res.id == live_res.id
            {
                if res.status == LiveReservationStatus::Recording && !paused_once {
                    paused_once = true;
                    let task_id = res.active_task_id.expect("Recording 必含活跃任务");
                    handle.pause(task_id);
                } else if res.status == LiveReservationStatus::Cancelled && paused_once {
                    assert_eq!(res.recorded_task_ids.len(), 1);
                    break;
                }
            }
        }
    });

    service.close().unwrap();
}

#[test]
fn transcode_validation_management_and_live_reservation_expiry() {
    let dir = test_dir("validation_and_expiry");
    let src = dir.join("input.ts");
    std::fs::copy(fixture_ts(), &src).unwrap();
    let rt = Runtime::new().unwrap();

    let (service, mut events) = open_service(&dir.join("solen.db"));
    let handle = (*service).clone();

    // 1. 转码配置边界校验与环境探测
    let bad_cfg_zero = TranscodeConfig {
        engine_mode: TranscodeEngineMode::Auto,
        custom_ffmpeg_path: None,
        component_manifest_url: None,
        max_concurrent: 0,
        min_free_bytes: 0,
        prefer_hw_accel: true,
    };
    assert!(handle.set_transcode_config(bad_cfg_zero).is_err());

    let bad_cfg_rel = TranscodeConfig {
        engine_mode: TranscodeEngineMode::CustomPath,
        custom_ffmpeg_path: Some(PathBuf::from("relative/ffmpeg")),
        component_manifest_url: None,
        max_concurrent: 1,
        min_free_bytes: 0,
        prefer_hw_accel: true,
    };
    assert!(handle.set_transcode_config(bad_cfg_rel).is_err());

    // 切为仅官方组件（未安装），稳定测试入队/失败/清理/取消路径（不依赖宿主 ffmpeg）
    handle
        .set_transcode_config(TranscodeConfig {
            engine_mode: TranscodeEngineMode::Component,
            custom_ffmpeg_path: None,
            component_manifest_url: None,
            max_concurrent: 2,
            min_free_bytes: 0,
            prefer_hw_accel: false,
        })
        .unwrap();
    let probe_env = rt.block_on(handle.transcode_probe_env()).unwrap().unwrap();
    assert!(probe_env.active_ffmpeg.is_none());

    // 2. transcode_enqueue 输入边界校验：相对路径、目录源、相对输出目录、非法文件名、超限目标大小
    assert!(
        handle
            .transcode_enqueue(NewTranscodeRequest {
                source_task_id: None,
                source_path: PathBuf::from("relative.ts"),
                preset: TranscodePreset::CompatibleMp4,
                output_dir: None,
                output_name: None,
                conflict: ConflictPolicy::AutoNumber,
                prefer_hw_accel: Some(false),
            })
            .is_err()
    );
    assert!(
        handle
            .transcode_enqueue(NewTranscodeRequest {
                source_task_id: None,
                source_path: dir.clone(),
                preset: TranscodePreset::CompatibleMp4,
                output_dir: None,
                output_name: None,
                conflict: ConflictPolicy::AutoNumber,
                prefer_hw_accel: Some(false),
            })
            .is_err()
    );
    assert!(
        handle
            .transcode_enqueue(NewTranscodeRequest {
                source_task_id: None,
                source_path: src.clone(),
                preset: TranscodePreset::CompatibleMp4,
                output_dir: Some(PathBuf::from("rel_out")),
                output_name: None,
                conflict: ConflictPolicy::AutoNumber,
                prefer_hw_accel: Some(false),
            })
            .is_err()
    );
    for bad_name in ["", "   ", "a/b.mp4", "..", "."] {
        assert!(
            handle
                .transcode_enqueue(NewTranscodeRequest {
                    source_task_id: None,
                    source_path: src.clone(),
                    preset: TranscodePreset::CompatibleMp4,
                    output_dir: None,
                    output_name: Some(bad_name.to_owned()),
                    conflict: ConflictPolicy::AutoNumber,
                    prefer_hw_accel: Some(false),
                })
                .is_err(),
            "非法输出名未被拦截: {bad_name:?}"
        );
    }
    assert!(
        handle
            .transcode_enqueue(NewTranscodeRequest {
                source_task_id: None,
                source_path: src.clone(),
                preset: TranscodePreset::TargetSize {
                    max_bytes: 1024,
                    codec: TargetVideoCodec::H264,
                },
                output_dir: None,
                output_name: None,
                conflict: ConflictPolicy::AutoNumber,
                prefer_hw_accel: Some(false),
            })
            .is_err()
    );

    // 3. 提交一条缺少引擎而失败的作业，验证 get / list / cancel(已失败返回 false) / remove / clear_finished / retry 不存在项
    let job = handle
        .transcode_enqueue(NewTranscodeRequest {
            source_task_id: None,
            source_path: src.clone(),
            preset: TranscodePreset::ExportMp3 {
                bitrate_kbps: 192,
                audio_stream_index: None,
            },
            output_dir: Some(dir.clone()),
            output_name: Some("export.mp3".to_owned()),
            conflict: ConflictPolicy::AutoNumber,
            prefer_hw_accel: Some(false),
        })
        .unwrap();
    let failed = rt.block_on(wait_transcode_terminal(&mut events, &handle, job.id));
    assert_eq!(failed.status, TranscodeJobStatus::Failed);
    assert_eq!(handle.transcode_get(job.id).unwrap().unwrap().id, job.id);
    assert_eq!(handle.transcode_list().unwrap().len(), 1);
    assert!(!handle.transcode_cancel(job.id).unwrap());
    assert!(handle.transcode_retry(TranscodeJobId(999_999)).is_err());

    // 再提交一条失败后分别验证 remove 与 clear_finished
    let job2 = handle
        .transcode_enqueue(NewTranscodeRequest {
            source_task_id: None,
            source_path: src,
            preset: TranscodePreset::CompactHevc,
            output_dir: Some(dir.clone()),
            output_name: None,
            conflict: ConflictPolicy::AutoNumber,
            prefer_hw_accel: Some(false),
        })
        .unwrap();
    let failed2 = rt.block_on(wait_transcode_terminal(&mut events, &handle, job2.id));
    assert_eq!(failed2.status, TranscodeJobStatus::Failed);
    assert!(handle.transcode_remove(job.id).unwrap());
    assert_eq!(handle.transcode_clear_finished().unwrap(), 1);
    assert!(handle.transcode_list().unwrap().is_empty());

    // 4. 直播预约：起一个持续 404 的本地端点并设置已过最大等待时长，验证自动收口为 Failed（超时未开播）及 list/get
    let offline_addr = rt.block_on(async {
        let app = Router::new().route(
            "/offline.m3u8",
            get(|| async { (StatusCode::NOT_FOUND, "not live").into_response() }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });
    let now = jiff::Timestamp::now().as_second();
    let expired_res = handle
        .live_reservation_create(NewLiveReservation {
            title: "长期未开播过期测试".to_owned(),
            url: format!("http://{offline_addr}/offline.m3u8"),
            headers: Vec::new(),
            folder: Some(dir),
            start_at: now - 120,
            end_at: None,
            segment_minutes: None,
            poll_interval_secs: 1,
            max_wait_minutes: 1,
            postprocess_preset_id: None,
        })
        .unwrap();
    assert_eq!(handle.live_reservation_list().unwrap().len(), 1);
    assert_eq!(
        handle
            .live_reservation_get(expired_res.id)
            .unwrap()
            .unwrap()
            .id,
        expired_res.id
    );

    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待未开播过期收口超时")
                .expect("事件通道关闭");
            if let Event::LiveReservationChanged(res) = ev
                && res.id == expired_res.id
                && res.status == LiveReservationStatus::Failed
            {
                assert!(res.recorded_task_ids.is_empty());
                break;
            }
        }
    });

    // 5. 复核回归（高危 2）：清理已 Failed 的历史直播预约不得重发 Failed 事件，也不得阻断 AfterQueueAction
    handle.set_after_queue_action(AfterQueueAction::Sleep);
    assert!(handle.live_reservation_remove(expired_res.id).unwrap());
    std::thread::sleep(Duration::from_millis(1200));
    while let Ok(ev) = events.try_recv() {
        if let Event::LiveReservationChanged(res) = ev {
            assert_ne!(
                res.id, expired_res.id,
                "删除历史 Failed 预约不得重发 LiveReservationChanged 事件"
            );
        }
    }
    let aq = handle.after_queue_state();
    assert_eq!(aq.action, AfterQueueAction::Sleep);
    assert!(
        aq.blocked_reasons.is_empty(),
        "删除历史 Failed 预约不得误阻断 AfterQueueAction: {aq:?}"
    );
    handle.cancel_after_queue_countdown();

    service.close().unwrap();
}

#[test]
fn review_regressions_source_sha_lock_on_retry_and_live_recording_crash_recovery() {
    let dir = test_dir("review_regressions");
    let db_path = dir.join("solen.db");
    let src = dir.join("source.ts");
    std::fs::copy(fixture_ts(), &src).unwrap();
    let rt = Runtime::new().unwrap();

    // 1. 复核回归（高危 1）：首次运行即使因缺少引擎失败，也已将原件 SHA-256 落库锁定；
    // 篡改原件后配置引擎重试，必须精确失败为 source-modified。
    {
        let (service, mut events) = open_service(&db_path);
        let handle = (*service).clone();
        handle
            .set_transcode_config(TranscodeConfig {
                engine_mode: TranscodeEngineMode::Component,
                custom_ffmpeg_path: None,
                component_manifest_url: None,
                max_concurrent: 1,
                min_free_bytes: 0,
                prefer_hw_accel: false,
            })
            .unwrap();
        let job = handle
            .transcode_enqueue(NewTranscodeRequest {
                source_task_id: None,
                source_path: src.clone(),
                preset: TranscodePreset::CompatibleMp4,
                output_dir: Some(dir.clone()),
                output_name: None,
                conflict: ConflictPolicy::AutoNumber,
                prefer_hw_accel: Some(false),
            })
            .unwrap();
        let failed = rt.block_on(wait_transcode_terminal(&mut events, &handle, job.id));
        assert_eq!(failed.status, TranscodeJobStatus::Failed);
        assert_eq!(failed.error_kind.as_deref(), Some("component-missing"));
        assert!(
            failed.source_sha256.is_some(),
            "首次失败前必须已落库锁定 source_sha256"
        );

        // 篡改原文件 1 字节
        let mut bytes = std::fs::read(&src).unwrap();
        bytes[0] ^= 0xFF;
        std::fs::write(&src, &bytes).unwrap();

        // 若本机有 ffmpeg，切换过去重试必须立刻命中 source-modified
        if let Some(ffmpeg) = discover_system_ffmpeg() {
            handle
                .set_transcode_config(TranscodeConfig {
                    engine_mode: TranscodeEngineMode::CustomPath,
                    custom_ffmpeg_path: Some(ffmpeg),
                    component_manifest_url: None,
                    max_concurrent: 1,
                    min_free_bytes: 0,
                    prefer_hw_accel: false,
                })
                .unwrap();
            let retried = handle.transcode_retry(job.id).unwrap();
            assert_eq!(retried.status, TranscodeJobStatus::Queued);
            let tampered = rt.block_on(wait_transcode_terminal(&mut events, &handle, job.id));
            assert_eq!(tampered.status, TranscodeJobStatus::Failed);
            assert_eq!(tampered.error_kind.as_deref(), Some("source-modified"));
        }

        // 2. 复核回归（中危 3）：写入两条模拟崩溃时停留在 recording 的直播预约（一条未到 end_at，一条已过 end_at）
        let now = jiff::Timestamp::now().as_second();
        let future_res = handle
            .live_reservation_create(NewLiveReservation {
                title: "崩溃恢复续录".to_owned(),
                url: "http://127.0.0.1:9/future.m3u8".to_owned(),
                headers: Vec::new(),
                folder: Some(dir.clone()),
                start_at: now + 3600,
                end_at: Some(now + 7200),
                segment_minutes: None,
                poll_interval_secs: 60,
                max_wait_minutes: 60,
                postprocess_preset_id: None,
            })
            .unwrap();
        let past_res = handle
            .live_reservation_create(NewLiveReservation {
                title: "崩溃恢复已结束".to_owned(),
                url: "http://127.0.0.1:9/past.m3u8".to_owned(),
                headers: Vec::new(),
                folder: Some(dir.clone()),
                start_at: now + 3600,
                end_at: Some(now + 7200),
                segment_minutes: None,
                poll_interval_secs: 60,
                max_wait_minutes: 60,
                postprocess_preset_id: None,
            })
            .unwrap();

        service.close().unwrap();
        drop(events);
        drop(handle);
        drop(service);

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE live_reservation SET status = 'recording', active_task_id = 42, segment_started_at = ?2 WHERE id = ?1",
            rusqlite::params![future_res.id.0, now - 60],
        )
        .unwrap();
        conn.execute(
            "UPDATE live_reservation SET status = 'recording', active_task_id = 43, start_at = ?2, end_at = ?3, segment_started_at = ?2 WHERE id = ?1",
            rusqlite::params![past_res.id.0, now - 120, now - 10],
        )
        .unwrap();
        drop(conn);

        let (reopened, _events2) = open_service(&db_path);
        let handle2 = (*reopened).clone();
        let got_future = handle2
            .live_reservation_get(future_res.id)
            .unwrap()
            .unwrap();
        assert_eq!(got_future.status, LiveReservationStatus::Polling);
        assert!(got_future.active_task_id.is_none());
        let got_past = handle2.live_reservation_get(past_res.id).unwrap().unwrap();
        assert_eq!(got_past.status, LiveReservationStatus::Done);
        assert!(got_past.active_task_id.is_none());
        assert!(got_past.finished_at.is_some());
        reopened.close().unwrap();
    }
}

#[test]
fn live_reservation_rotates_segments_on_schedule() {
    let dir = test_dir("live_segment_rotation");
    let db_path = dir.join("solen.db");
    let ts_bytes = Arc::new(std::fs::read(fixture_ts()).unwrap());

    let rt = Runtime::new().unwrap();
    let addr = rt.block_on(async {
        let ts_for_seg = Arc::clone(&ts_bytes);
        let app = Router::new()
            .route(
                "/live.m3u8",
                get(|| async {
                    let body = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2.0,\n/seg.ts\n#EXTINF:2.0,\n/seg.ts\n";
                    (
                        StatusCode::OK,
                        [("content-type", "application/vnd.apple.mpegurl")],
                        body,
                    )
                        .into_response()
                }),
            )
            .route(
                "/seg.ts",
                get(move || {
                    let body = Arc::clone(&ts_for_seg);
                    async move {
                        (
                            StatusCode::OK,
                            [("content-type", "video/mp2t")],
                            body.as_ref().clone(),
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let (service, mut events) = open_service(&db_path);
    let handle = (*service).clone();
    let save_dir = dir.join("out");
    std::fs::create_dir_all(&save_dir).unwrap();
    let now = jiff::Timestamp::now().as_second();

    let res = handle
        .live_reservation_create(NewLiveReservation {
            title: "定时分段切换测试".to_owned(),
            url: format!("http://{addr}/live.m3u8"),
            headers: Vec::new(),
            folder: Some(save_dir),
            start_at: now,
            end_at: Some(now + 600),
            segment_minutes: Some(1),
            poll_interval_secs: 1,
            max_wait_minutes: 5,
            postprocess_preset_id: None,
        })
        .unwrap();

    rt.block_on(async {
        let mut first_task_id = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待定时分段切换超时")
                .expect("事件通道关闭");
            if let Event::LiveReservationChanged(snap) = ev
                && snap.id == res.id
                && snap.status == LiveReservationStatus::Recording
            {
                if first_task_id.is_none() {
                    first_task_id = snap.active_task_id;
                    assert_eq!(snap.recorded_task_ids.len(), 1);
                    // 回拨 segment_started_at 超过 segment_minutes(1m) 触发真实分段轮换
                    let conn = rusqlite::Connection::open(&db_path).unwrap();
                    conn.execute(
                        "UPDATE live_reservation SET segment_started_at = ?2 WHERE id = ?1",
                        rusqlite::params![res.id.0, now - 120],
                    )
                    .unwrap();
                } else if snap.recorded_task_ids.len() >= 2 {
                    assert_ne!(snap.active_task_id, first_task_id);
                    break;
                }
            }
        }
    });

    let cancelled = handle.live_reservation_cancel(res.id).unwrap().unwrap();
    assert_eq!(cancelled.status, LiveReservationStatus::Cancelled);
    service.close().unwrap();
}

#[test]
fn live_reservation_probe_now_advances_waiting_and_recovers_failed_reservation() {
    let dir = test_dir("live_probe_now");
    let ts_bytes = Arc::new(std::fs::read(fixture_ts()).unwrap());
    let online = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let rt = Runtime::new().unwrap();
    let addr = rt.block_on(async {
        let online_for_pl = Arc::clone(&online);
        let ts_for_seg = Arc::clone(&ts_bytes);
        let seq = Arc::new(AtomicUsize::new(1));
        let app = Router::new()
            .route(
                "/live.m3u8",
                get(move || {
                    let is_on = online_for_pl.load(Ordering::SeqCst);
                    let cur = seq.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if !is_on {
                            (StatusCode::NOT_FOUND, "not yet live").into_response()
                        } else {
                            let body = format!(
                                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:{cur}\n#EXTINF:1.0,\n/seg.ts\n"
                            );
                            (StatusCode::OK, body).into_response()
                        }
                    }
                }),
            )
            .route(
                "/seg.ts",
                get(move || {
                    let data = Arc::clone(&ts_for_seg);
                    async move { (StatusCode::OK, (*data).clone()) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let (service, mut events) = open_service(&dir.join("solen.db"));
    let handle = (*service).clone();
    let now = jiff::Timestamp::now().as_second();

    // 1. 先建一条已超最大等待时间而自动变为 Failed 的预约
    let expired = handle
        .live_reservation_create(NewLiveReservation {
            title: "等待开播手动探测".to_owned(),
            url: format!("http://{addr}/live.m3u8"),
            headers: Vec::new(),
            folder: Some(dir.clone()),
            start_at: now - 180,
            end_at: Some(now + 180),
            segment_minutes: None,
            poll_interval_secs: 60,
            max_wait_minutes: 1,
            postprocess_preset_id: None,
        })
        .unwrap();
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待过期转 Failed 超时")
                .expect("事件通道关闭");
            if let Event::LiveReservationChanged(snap) = ev
                && snap.id == expired.id
                && snap.status == LiveReservationStatus::Failed
            {
                break;
            }
        }
    });

    // 2. 开启上游直播流，调用 live_reservation_probe_now 立即唤醒探测并自动建单进入 Recording（无需等 60s 轮询周期）
    online.store(true, Ordering::SeqCst);
    let probed = handle.live_reservation_probe_now(expired.id).unwrap();
    assert_eq!(probed.status, LiveReservationStatus::Polling);
    assert!(probed.last_error.is_none());

    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待立即探测开播超时")
                .expect("事件通道关闭");
            if let Event::LiveReservationChanged(snap) = ev
                && snap.id == expired.id
                && snap.status == LiveReservationStatus::Recording
            {
                assert!(snap.active_task_id.is_some());
                break;
            }
        }
    });

    // Recording 状态下再次调用 live_reservation_probe_now 应明确报错
    assert!(handle.live_reservation_probe_now(expired.id).is_err());
    let _ = handle.live_reservation_cancel(expired.id).unwrap();

    // 3. 验证在途探活事件对（probing: true -> false）、无结束时间带历史分段预约超时退出不变量及删除通知
    online.store(false, Ordering::SeqCst);
    let db_path = dir.join("solen.db");
    let open_ended = handle
        .live_reservation_create(NewLiveReservation {
            title: "无结束时间恢复超时验证".to_owned(),
            url: format!("http://{addr}/live.m3u8"),
            headers: Vec::new(),
            folder: Some(dir.clone()),
            start_at: now + 3600,
            end_at: None,
            segment_minutes: None,
            poll_interval_secs: 60,
            max_wait_minutes: 1,
            postprocess_preset_id: None,
        })
        .unwrap();
    let _ = handle.live_reservation_probe_now(open_ended.id).unwrap();
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut saw_true = false;
        let mut saw_false = false;
        while !(saw_true && saw_false) {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待 LiveReservationProbing 事件对超时")
                .expect("事件通道关闭");
            if let Event::LiveReservationProbing { id, probing } = ev
                && id == open_ended.id
            {
                if probing {
                    saw_true = true;
                } else {
                    assert!(saw_true, "probing=false 必须在 probing=true 之后发出");
                    saw_false = true;
                }
            }
        }
    });

    service.close().unwrap();
    drop(events);
    drop(handle);
    drop(service);

    // 模拟一条 end_at IS NULL 但已有历史录制分段（recorded_task_ids 非空）且已超过等待窗口的轮询预约，
    // 验证调度器不会因其曾录制过分段而陷入永久轮询。
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE live_reservation
             SET status = 'polling',
                 start_at = ?2,
                 recorded_task_ids_json = '[999]'
             WHERE id = ?1",
            rusqlite::params![open_ended.id.0, now - 180],
        )
        .unwrap();
    }
    let (service2, mut events2) = open_service(&db_path);
    let handle2 = (*service2).clone();
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let ev = tokio::time::timeout_at(deadline, events2.recv())
                .await
                .expect("等待无结束时间带历史分段预约超时收尾")
                .expect("事件通道关闭");
            if let Event::LiveReservationChanged(snap) = ev
                && snap.id == open_ended.id
                && snap.status == LiveReservationStatus::Failed
            {
                assert!(
                    snap.last_error
                        .as_deref()
                        .unwrap_or_default()
                        .contains("超过最长等待时间")
                );
                break;
            }
        }
    });
    assert!(handle2.live_reservation_remove(open_ended.id).unwrap());
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let ev = tokio::time::timeout_at(deadline, events2.recv())
                .await
                .expect("等待 LiveReservationRemoved 事件超时")
                .expect("事件通道关闭");
            if let Event::LiveReservationRemoved { id } = ev
                && id == open_ended.id
            {
                break;
            }
        }
    });
    service2.close().unwrap();
}

#[cfg(unix)]
#[test]
fn transcode_cancels_queued_and_running_jobs_with_mock_ffmpeg() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = test_dir("transcode_cancel_mock");
    let src = dir.join("clip.ts");
    std::fs::copy(fixture_ts(), &src).unwrap();

    let mock_ffmpeg = dir.join("mock-ffmpeg.sh");
    std::fs::write(
        &mock_ffmpeg,
        "#!/bin/sh\ncase \"$*\" in\n  *-version*) echo 'ffmpeg version 7.1-mock Copyright (c) 2000-2025 the FFmpeg developers'; exit 0 ;;\n  *-encoders*) echo ' V..... libx264 H.264'; echo ' A..... aac AAC'; exit 0 ;;\n  *) echo 'out_time_us=500000'; sleep 10; exit 0 ;;\nesac\n",
    )
    .unwrap();
    std::fs::set_permissions(&mock_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

    let rt = Runtime::new().unwrap();
    let (service, mut events) = open_service(&dir.join("solen.db"));
    let handle = (*service).clone();
    handle
        .set_transcode_config(TranscodeConfig {
            engine_mode: TranscodeEngineMode::CustomPath,
            custom_ffmpeg_path: Some(mock_ffmpeg),
            component_manifest_url: None,
            max_concurrent: 1,
            min_free_bytes: 0,
            prefer_hw_accel: false,
        })
        .unwrap();

    let job1 = handle
        .transcode_enqueue(NewTranscodeRequest {
            source_task_id: None,
            source_path: src.clone(),
            preset: TranscodePreset::CompatibleMp4,
            output_dir: Some(dir.clone()),
            output_name: Some("first.mp4".to_owned()),
            conflict: ConflictPolicy::AutoNumber,
            prefer_hw_accel: Some(false),
        })
        .unwrap();
    let job2 = handle
        .transcode_enqueue(NewTranscodeRequest {
            source_task_id: None,
            source_path: src,
            preset: TranscodePreset::CompatibleMp4,
            output_dir: Some(dir),
            output_name: Some("second.mp4".to_owned()),
            conflict: ConflictPolicy::AutoNumber,
            prefer_hw_accel: Some(false),
        })
        .unwrap();

    // 等 job1 进入运行中并推送进度后，先取消排队中的 job2，再取消运行中的 job1
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待 job1 进入运行超时")
                .expect("事件通道关闭");
            if let Event::TranscodeChanged(snap) = ev
                && snap.id == job1.id
                && snap.status == TranscodeJobStatus::Running
                && snap.progress_permille > 0
            {
                break;
            }
        }

        assert!(handle.transcode_cancel(job2.id).unwrap());
        assert_eq!(
            handle.transcode_get(job2.id).unwrap().unwrap().status,
            TranscodeJobStatus::Cancelled
        );

        assert!(handle.transcode_cancel(job1.id).unwrap());
        let final1 = wait_transcode_terminal(&mut events, &handle, job1.id).await;
        assert_eq!(final1.status, TranscodeJobStatus::Cancelled);
    });

    service.close().unwrap();
}

#[cfg(unix)]
#[test]
fn transcode_pipeline_with_mock_ffmpeg_covers_hw_fallback_presets_disk_guard_and_tamper() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = test_dir("transcode_pipeline_mock");
    let src = dir.join("sample.ts");
    std::fs::copy(fixture_ts(), &src).unwrap();
    let src_bytes = std::fs::read(&src).unwrap();
    let src_sha = solen_toolbox::safety::sha256_file(&src).unwrap();

    // 自包含 mock ffmpeg：
    // - 报告同时存在硬件编码器（h264_videotoolbox / hevc_videotoolbox）与软件编码器
    // - 使用硬件编码器时故意报错退出，验证自动回退 CPU 软编链路
    // - 根据输出目录名控制是否输出超大文件，验证限大小超限自动缩码重试与超限硬拒绝
    let mock_ffmpeg = dir.join("mock-ffmpeg-full.sh");
    let oversize_flag = dir.join("oversize.flag");
    let script = format!(
        "#!/bin/sh\n\
         case \"$*\" in\n\
           *-version*) echo 'ffmpeg version 8.0-mock Copyright (c) 2000-2025 the FFmpeg developers'; exit 0 ;;\n\
           *-encoders*)\n\
             echo ' V..... h264_videotoolbox VideoToolbox H.264'\n\
             echo ' V..... libx264 H.264'\n\
             echo ' V..... hevc_videotoolbox VideoToolbox HEVC'\n\
             echo ' V..... libx265 HEVC'\n\
             echo ' A..... aac AAC'\n\
             echo ' A..... libmp3lame MP3'\n\
             exit 0 ;;\n\
         esac\n\
         case \"$*\" in\n\
           *h264_videotoolbox*|*hevc_videotoolbox*)\n\
             echo 'hw encoder unavailable in test runner' >&2\n\
             exit 1 ;;\n\
         esac\n\
         out=''\n\
         for arg in \"$@\"; do out=\"$arg\"; done\n\
         echo 'out_time_us=1000000'\n\
         echo 'progress=end'\n\
         if [ -f '{}' ]; then\n\
           cp '{}' \"$out\"\n\
           dd if=/dev/zero bs=1024 count=700 2>/dev/null >> \"$out\"\n\
         else\n\
           cp '{}' \"$out\"\n\
         fi\n\
         exit 0\n",
        oversize_flag.display(),
        src.display(),
        src.display()
    );
    std::fs::write(&mock_ffmpeg, script).unwrap();
    std::fs::set_permissions(&mock_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

    let rt = Runtime::new().unwrap();
    let (service, mut events) = open_service(&dir.join("solen.db"));
    let handle = (*service).clone();
    handle
        .set_transcode_config(TranscodeConfig {
            engine_mode: TranscodeEngineMode::CustomPath,
            custom_ffmpeg_path: Some(mock_ffmpeg.clone()),
            component_manifest_url: None,
            max_concurrent: 2,
            min_free_bytes: 0,
            prefer_hw_accel: true,
        })
        .unwrap();

    // 1. CompatibleMp4（开启 prefer_hw_accel）：硬件编码器报错后自动回退 libx264 成功，原件哈希不变
    let j_compat = handle
        .transcode_enqueue(NewTranscodeRequest {
            source_task_id: None,
            source_path: src.clone(),
            preset: TranscodePreset::CompatibleMp4,
            output_dir: Some(dir.clone()),
            output_name: Some("compat.mp4".to_owned()),
            conflict: ConflictPolicy::AutoNumber,
            prefer_hw_accel: Some(true),
        })
        .unwrap();
    let d_compat = rt.block_on(wait_transcode_terminal(&mut events, &handle, j_compat.id));
    assert_eq!(d_compat.status, TranscodeJobStatus::Done, "{d_compat:?}");
    assert_eq!(d_compat.encoder_used.as_deref(), Some("libx264"));
    assert_eq!(d_compat.hw_accel, Some(solen_app::HwAccelKind::Software));
    assert!(d_compat.final_path.as_deref().unwrap().is_file());

    // 2. CompactHevc + ExportMp3 全路径通过
    let j_hevc = handle
        .transcode_enqueue(NewTranscodeRequest {
            source_task_id: None,
            source_path: src.clone(),
            preset: TranscodePreset::CompactHevc,
            output_dir: Some(dir.clone()),
            output_name: Some("compact.mp4".to_owned()),
            conflict: ConflictPolicy::AutoNumber,
            prefer_hw_accel: Some(true),
        })
        .unwrap();
    let d_hevc = rt.block_on(wait_transcode_terminal(&mut events, &handle, j_hevc.id));
    assert_eq!(d_hevc.status, TranscodeJobStatus::Done, "{d_hevc:?}");
    assert_eq!(d_hevc.encoder_used.as_deref(), Some("libx265"));

    let j_mp3 = handle
        .transcode_enqueue(NewTranscodeRequest {
            source_task_id: None,
            source_path: src.clone(),
            preset: TranscodePreset::ExportMp3 {
                bitrate_kbps: 192,
                audio_stream_index: None,
            },
            output_dir: Some(dir.clone()),
            output_name: Some("track.mp3".to_owned()),
            conflict: ConflictPolicy::AutoNumber,
            prefer_hw_accel: Some(false),
        })
        .unwrap();
    let d_mp3 = rt.block_on(wait_transcode_terminal(&mut events, &handle, j_mp3.id));
    assert_eq!(d_mp3.status, TranscodeJobStatus::Done, "{d_mp3:?}");
    assert_eq!(d_mp3.encoder_used.as_deref(), Some("libmp3lame"));

    // 3. TargetSize 正常合规通过 + 强制超限触发缩码重试仍超限严禁标为成功
    let generous_cap = (src_bytes.len() as u64)
        .saturating_mul(2)
        .max(2 * 1024 * 1024);
    let j_ts_ok = handle
        .transcode_enqueue(NewTranscodeRequest {
            source_task_id: None,
            source_path: src.clone(),
            preset: TranscodePreset::TargetSize {
                max_bytes: generous_cap,
                codec: TargetVideoCodec::H264,
            },
            output_dir: Some(dir.clone()),
            output_name: Some("sized_ok.mp4".to_owned()),
            conflict: ConflictPolicy::AutoNumber,
            prefer_hw_accel: Some(false),
        })
        .unwrap();
    let d_ts_ok = rt.block_on(wait_transcode_terminal(&mut events, &handle, j_ts_ok.id));
    assert_eq!(d_ts_ok.status, TranscodeJobStatus::Done, "{d_ts_ok:?}");

    std::fs::write(&oversize_flag, b"1").unwrap();
    let strict_cap = (src_bytes.len() as u64).saturating_mul(2).max(512 * 1024);
    let j_ts_over = handle
        .transcode_enqueue(NewTranscodeRequest {
            source_task_id: None,
            source_path: src.clone(),
            preset: TranscodePreset::TargetSize {
                max_bytes: strict_cap,
                codec: TargetVideoCodec::Hevc,
            },
            output_dir: Some(dir.clone()),
            output_name: Some("sized_over.mp4".to_owned()),
            conflict: ConflictPolicy::AutoNumber,
            prefer_hw_accel: Some(false),
        })
        .unwrap();
    let d_ts_over = rt.block_on(wait_transcode_terminal(&mut events, &handle, j_ts_over.id));
    assert_eq!(d_ts_over.status, TranscodeJobStatus::Failed);
    assert_eq!(
        d_ts_over.error_kind.as_deref(),
        Some("target-size-exceeded")
    );
    assert!(!dir.join("sized_over.mp4").exists());
    std::fs::remove_file(&oversize_flag).unwrap();

    // 4. 磁盘可用空间不足保护 + 原件篡改重试拒绝（均不依赖宿主 ffmpeg）
    handle
        .set_transcode_config(TranscodeConfig {
            engine_mode: TranscodeEngineMode::CustomPath,
            custom_ffmpeg_path: Some(mock_ffmpeg.clone()),
            component_manifest_url: None,
            max_concurrent: 1,
            min_free_bytes: u64::MAX / 4,
            prefer_hw_accel: false,
        })
        .unwrap();
    let j_disk = handle
        .transcode_enqueue(NewTranscodeRequest {
            source_task_id: None,
            source_path: src.clone(),
            preset: TranscodePreset::CompatibleMp4,
            output_dir: Some(dir.clone()),
            output_name: None,
            conflict: ConflictPolicy::AutoNumber,
            prefer_hw_accel: Some(false),
        })
        .unwrap();
    let d_disk = rt.block_on(wait_transcode_terminal(&mut events, &handle, j_disk.id));
    assert_eq!(d_disk.status, TranscodeJobStatus::Failed);
    assert_eq!(
        d_disk.error_kind.as_deref(),
        Some("insufficient-disk-space")
    );
    assert_eq!(d_disk.source_sha256.as_deref(), Some(src_sha.as_str()));

    // 放开磁盘上限但篡改原文件 1 字节，重试必须命中 source-modified
    handle
        .set_transcode_config(TranscodeConfig {
            engine_mode: TranscodeEngineMode::CustomPath,
            custom_ffmpeg_path: Some(mock_ffmpeg),
            component_manifest_url: None,
            max_concurrent: 1,
            min_free_bytes: 0,
            prefer_hw_accel: false,
        })
        .unwrap();
    let mut tampered_bytes = src_bytes;
    tampered_bytes[0] ^= 0xAA;
    std::fs::write(&src, &tampered_bytes).unwrap();
    let retried = handle.transcode_retry(j_disk.id).unwrap();
    assert_eq!(retried.status, TranscodeJobStatus::Queued);
    let d_tamper = rt.block_on(wait_transcode_terminal(&mut events, &handle, j_disk.id));
    assert_eq!(d_tamper.status, TranscodeJobStatus::Failed);
    assert_eq!(d_tamper.error_kind.as_deref(), Some("source-modified"));

    assert_eq!(handle.transcode_clear_finished().unwrap(), 6);
    service.close().unwrap();
}
