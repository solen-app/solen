//! 批量预览、三层去重、100 条混合链接批次验收、只重试失败项与重启持久化的端到端集成测试。

use std::collections::HashMap;
use std::future::Future;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use hs_m3u8_core::{Proxy, Url};
use solen_app::page::Cookie;
use solen_app::{
    Ask, BatchDuplicate, BatchId, BatchItemOverride, BatchPhase, BatchProbeState, BatchSource,
    Event, FailureKind, Page, PageAsk, PageEvent, PageHost, PagePace, PageSession, PluginConfig,
    Service, Setting, Status, Store, SubmitOutcome, TaskId, TorrentNetwork, Verdict,
};
use tokio::runtime::Runtime;
use tokio::sync::{Notify, mpsc};

fn scratch(name: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "solen-batches-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    dir
}

fn open_service(dir: &Path) -> (Service, mpsc::UnboundedReceiver<Event>) {
    let store = Store::open(&dir.join("tasks.sqlite")).unwrap();
    let (service, events) = Service::new(
        store,
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig::without_plugins(dir.join("plugins")),
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();
    (service, events)
}

/// 取走服务，使 SQLite 连接在读取库文件、重开服务或删除临时目录之前释放。
fn close_service(service: Service) {
    service.close().unwrap();
}

fn fixture_ts_segment() -> Vec<u8> {
    std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/ts_a/seg0.ts"),
    )
    .unwrap()
}

/// 遇到 `/manual-play` 网页时保持打开但不发出视频流，使该任务在超时后停在 `Waiting(Ask::Page(Play))`。
struct PlayWaitingPage {
    _tx: mpsc::UnboundedSender<PageEvent>,
}

impl Page for PlayWaitingPage {
    fn cookies(
        &self,
        _: &Url,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Cookie>, String>> + Send>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

struct PlayWaitingHost;

impl PageHost for PlayWaitingHost {
    fn open(&self, _: TaskId, url: &Url, _: &Proxy) -> Option<PageSession> {
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(PageEvent::Navigated);
        if url.path().starts_with("/vip/") {
            let _ = tx.send(PageEvent::Verdict(Verdict::Refused(403)));
        } else if url.path() == "/challenge-wall" {
            let _ = tx.send(PageEvent::Challenge(true));
            let _ = tx.send(PageEvent::Verdict(Verdict::Page));
            let _ = tx.send(PageEvent::Title("需要人机验证的课程页".to_owned()));
        } else {
            let _ = tx.send(PageEvent::Verdict(Verdict::Page));
            let _ = tx.send(PageEvent::Title("需要手动点击播放的课程页".to_owned()));
        }
        Some(PageSession {
            events: rx,
            page: Box::new(PlayWaitingPage { _tx: tx }),
        })
    }
}

#[test]
fn hundred_item_mixed_batch_completes_ninety_seven_while_three_wait_or_fail() {
    let dir = scratch("hundred");
    let downloads = dir.join("downloads");
    let rt = Runtime::new().unwrap();
    let segment = fixture_ts_segment();

    let base = rt.block_on(async move {
        let seg_arc = Arc::new(segment);
        let app = axum::Router::new()
            .route(
                "/files/{name}",
                axum::routing::get(|axum::extract::Path(name): axum::extract::Path<String>| async move {
                    let payload = format!("file-payload-{name}").into_bytes();
                    (
                        [
                            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                            (header::CONTENT_LENGTH, payload.len().to_string()),
                            (header::ACCEPT_RANGES, "bytes".to_owned()),
                        ],
                        payload,
                    )
                        .into_response()
                }),
            )
            .route(
                "/hls/{name}/master.m3u8",
                axum::routing::get(|axum::extract::Path(name): axum::extract::Path<String>| async move {
                    let body = format!(
                        "#EXTM3U\n\
                         #EXT-X-STREAM-INF:BANDWIDTH=1200000,RESOLUTION=1280x720\n/hls/{name}/720.m3u8\n\
                         #EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=3840x2160\n/hls/{name}/2160.m3u8\n"
                    );
                    (
                        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        body,
                    )
                        .into_response()
                }),
            )
            .route(
                "/hls/{name}/{tier}",
                axum::routing::get(|axum::extract::Path((_name, tier)): axum::extract::Path<(String, String)>| async move {
                    if !tier.ends_with(".m3u8") {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    let playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\n/seg0.ts\n#EXT-X-ENDLIST\n";
                    (
                        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        playlist,
                    )
                        .into_response()
                }),
            )
            .route(
                "/seg0.ts",
                axum::routing::get({
                    let seg = seg_arc.clone();
                    move || {
                        let seg = seg.clone();
                        async move {
                            ([(header::CONTENT_TYPE, "video/mp2t")], (*seg).clone()).into_response()
                        }
                    }
                }),
            )
            .route(
                "/vip/{name}",
                axum::routing::get(|| async { StatusCode::FORBIDDEN.into_response() }),
            )
            .route(
                "/manual-play",
                axum::routing::get(|| async {
                    ([(header::CONTENT_TYPE, "text/html")], "<html><body>play</body></html>")
                        .into_response()
                }),
            )
            .route(
                "/challenge-wall",
                axum::routing::get(|| async {
                    ([(header::CONTENT_TYPE, "text/html")], "<html><body>challenge</body></html>")
                        .into_response()
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    });

    let (service, _events) = open_service(&dir);
    service.configure(vec![Setting::MaxConcurrent(6)]).unwrap();
    service.set_page_host(
        Arc::new(PlayWaitingHost),
        PagePace {
            decide_within: Duration::from_secs(5),
            adopt_after: Duration::from_millis(80),
            play_after: Duration::from_millis(180),
        },
    );

    // 构造 100 条不同的有效混合链接：
    // - 77 条直链文件（/files/item-01.bin .. item-77.bin）
    // - 20 条多档 HLS 视频（/hls/lesson-01/master.m3u8 .. lesson-20/master.m3u8）
    // - 1 条返回 403 需补充凭据的链接（/vip/secret-1.mp4）
    // - 1 条需人机验证的网页链接（/challenge-wall）
    // - 1 条需人工点击播放的网页链接（/manual-play）
    let mut lines = Vec::with_capacity(100);
    for i in 1..=77 {
        lines.push(format!("{base}/files/item-{i:02}.bin"));
    }
    for i in 1..=20 {
        lines.push(format!("{base}/hls/lesson-{i:02}/master.m3u8"));
    }
    lines.push(format!("{base}/vip/secret-1.mp4"));
    lines.push(format!("{base}/challenge-wall"));
    lines.push(format!("{base}/manual-play"));
    assert_eq!(lines.len(), 100);

    let text = lines.join("\n");
    let outcome = rt
        .block_on(service.submit_text(
            &text,
            Some("百条混合课程批次".to_owned()),
            BatchSource::Paste,
            &downloads,
            true,
            1_700_000_000,
        ))
        .unwrap()
        .unwrap();

    let SubmitOutcome::Batch(preview) = outcome else {
        panic!("100 条有效链接必须先进入批量预览");
    };
    assert_eq!(preview.phase, BatchPhase::Previewing);
    assert_eq!(preview.items.len(), 100);

    // 设置批次偏好：720p 上限 + `{序号} {标题}` 命名模板（100 条应按 3 位零填充 `001`..`100`）
    let mut prefs = preview.preferences.clone();
    prefs.max_height = NonZeroU32::new(720);
    prefs.naming_template = "{序号} {标题}".to_owned();
    let updated = service.set_batch_preferences(preview.id, prefs).unwrap();
    assert!(
        solen_app::preview_first_file_name(&updated)
            .as_deref()
            .is_some_and(|name| name.starts_with("001 ")),
        "100 条批次首条文件名预览须为 3 位零填充：{:?}",
        solen_app::preview_first_file_name(&updated)
    );

    // 不必等待全部 100 条后台探测完成，直接点击「开始下载」
    let started = rt
        .block_on(service.start_batch(preview.id, 1_700_000_010))
        .unwrap()
        .unwrap();
    assert_eq!(started.phase, BatchPhase::Active);

    // 验证 100 个子任务按预览顺序分配了严格递增的连续 queue_pos
    let initial_tasks = service.tasks().unwrap();
    assert_eq!(initial_tasks.len(), 100);
    let mut id_to_pos: HashMap<TaskId, i64> = HashMap::new();
    for t in &initial_tasks {
        assert_eq!(t.batch_id, Some(preview.id));
        id_to_pos.insert(t.id, t.queue_pos);
    }
    let ordered_pos: Vec<i64> = started
        .items
        .iter()
        .map(|item| id_to_pos[&item.task_id.expect("全部 100 条均已勾选启动")])
        .collect();
    for pair in ordered_pos.windows(2) {
        assert!(
            pair[0] < pair[1],
            "子任务 queue_pos 必须按预览顺序递增：{ordered_pos:?}"
        );
    }

    // 等待全部 100 个子任务收敛：97 个自动完成（Done），1 个 403 失败，1 个停在人机验证，1 个停在点击播放
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        loop {
            let tasks = service.tasks().unwrap();
            let done = tasks.iter().filter(|t| t.status == Status::Done).count();
            let waiting_play = tasks
                .iter()
                .filter(|t| t.status == Status::Waiting(Ask::Page(PageAsk::Play)))
                .count();
            let waiting_challenge = tasks
                .iter()
                .filter(|t| t.status == Status::Waiting(Ask::Page(PageAsk::Challenge)))
                .count();
            let failed_403 = tasks
                .iter()
                .filter(|t| matches!(t.status, Status::Failed(ref f) if f.kind == FailureKind::Status(403)))
                .count();
            if done == 97 && waiting_play == 1 && waiting_challenge == 1 && failed_403 == 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "100 条批次未在预期时间内收敛：done={done}, waiting_play={waiting_play}, waiting_challenge={waiting_challenge}, failed_403={failed_403}"
            );
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    });

    let final_tasks = service.tasks().unwrap();
    assert!(
        final_tasks
            .iter()
            .any(|t| t.status == Status::Done && t.spec.title.starts_with("001 ")),
        "首条完成任务须套用 001 前缀"
    );
    assert!(
        final_tasks
            .iter()
            .any(|t| t.status == Status::Done && t.spec.title.starts_with("097 ")),
        "第 97 条完成任务须套用 097 前缀"
    );

    close_service(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn deduplication_keeps_distinct_resources_with_reused_etags_and_respects_track_overrides() {
    let dir = scratch("dedup");
    let downloads = dir.join("downloads");
    let rt = Runtime::new().unwrap();
    let segment = Arc::new(fixture_ts_segment());

    let (origin_a, origin_b) = rt.block_on(async {
        let make_origin_a = {
            let seg = segment.clone();
            axum::Router::new()
                .route(
                    "/mirror1/archive.bin",
                    axum::routing::get(|| async {
                        (
                            [
                                (header::CONTENT_TYPE, "application/octet-stream"),
                                (header::CONTENT_LENGTH, "16"),
                                (header::ETAG, "\"strong-same-1\""),
                            ],
                            b"0123456789abcdef".to_vec(),
                        )
                            .into_response()
                    }),
                )
                .route(
                    "/mirror2/archive-copy.bin",
                    axum::routing::get(|| async {
                        (
                            [
                                (header::CONTENT_TYPE, "application/octet-stream"),
                                (header::CONTENT_LENGTH, "16"),
                                (header::ETAG, "\"strong-same-1\""),
                            ],
                            b"fedcba9876543210".to_vec(),
                        )
                            .into_response()
                    }),
                )
                .route(
                    "/weak1/note.txt",
                    axum::routing::get(|| async {
                        (
                            [
                                (header::CONTENT_TYPE, "text/plain"),
                                (header::CONTENT_LENGTH, "5"),
                                (header::ETAG, "W/\"weak-etag\""),
                            ],
                            b"hello".to_vec(),
                        )
                            .into_response()
                    }),
                )
                .route(
                    "/weak2/other.txt",
                    axum::routing::get(|| async {
                        (
                            [
                                (header::CONTENT_TYPE, "text/plain"),
                                (header::CONTENT_LENGTH, "5"),
                                (header::ETAG, "W/\"weak-etag\""),
                            ],
                            b"world".to_vec(),
                        )
                            .into_response()
                    }),
                )
                .route(
                    "/talk/master.m3u8",
                    axum::routing::get(|| async {
                        (
                            [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\n/seg0.ts\n#EXT-X-ENDLIST\n",
                        )
                            .into_response()
                    }),
                )
                .route(
                    "/seg0.ts",
                    axum::routing::get(move || {
                        let seg = seg.clone();
                        async move {
                            ([(header::CONTENT_TYPE, "video/mp2t")], (*seg).clone()).into_response()
                        }
                    }),
                )
        };
        // Origin B：不同端口（跨源），即使返回相同强 ETag "\"strong-same-1\"" 且同名同精确大小，也只能判为疑似重复而绝不合并
        let make_origin_b = axum::Router::new().route(
            "/cdn/archive.bin",
            axum::routing::get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, "application/octet-stream"),
                        (header::CONTENT_LENGTH, "16"),
                        (header::ETAG, "\"strong-same-1\""),
                    ],
                    b"0123456789abcdef".to_vec(),
                )
                    .into_response()
            }),
        );

        let la = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = la.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(la, make_origin_a).await.unwrap() });

        let lb = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = lb.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(lb, make_origin_b).await.unwrap() });

        (format!("http://{addr_a}"), format!("http://{addr_b}"))
    });

    let (service, _events) = open_service(&dir);

    // 先把 `/talk/master.m3u8` 作为普通视频单任务下载完成，使其成为「列表已有」任务
    let hls_url = format!("{origin_a}/talk/master.m3u8");
    let single = rt
        .block_on(service.paste(&hls_url, &downloads, 1_700_000_000))
        .unwrap();
    let existing_hls_id = single[0].as_ref().unwrap().id;
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while service.task(existing_hls_id).unwrap().status != Status::Done {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    });

    // 同一文件的两个查询参数代表不同资源，服务器对所有资源返回相同 ETag。
    let existing_url = format!("{origin_a}/mirror1/archive.bin?version=1");
    let existing = rt
        .block_on(service.paste(&existing_url, &downloads, 1_700_000_010))
        .unwrap();
    let existing_file_id = existing[0].as_ref().unwrap().id;
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while service.task(existing_file_id).unwrap().status != Status::Done {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    });
    let batch_input = [
        format!("{origin_a}/mirror1/archive.bin"),
        format!("{origin_a}/mirror2/archive-copy.bin"),
        format!("{origin_a}/weak1/note.txt"),
        format!("{origin_a}/weak2/other.txt"),
        format!("{origin_b}/cdn/archive.bin"),
        hls_url.clone(),
        existing_url.clone(),
        format!("{existing_url}#fragment"),
        "not-a-valid-url".to_owned(),
    ]
    .join("\n");

    let SubmitOutcome::Batch(created) = rt
        .block_on(service.submit_text(
            &batch_input,
            None,
            BatchSource::Paste,
            &downloads,
            true,
            1_700_000_100,
        ))
        .unwrap()
        .unwrap()
    else {
        panic!("应进入批量预览");
    };

    // 等待全部可探测条目结束 Probing
    let probed = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
        loop {
            let b = service.batch(created.id).unwrap();
            if b.items
                .iter()
                .all(|i| !matches!(i.probe_state, BatchProbeState::Probing))
            {
                break b;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    });

    // 同源强 ETag 和长度都一样，地址不同也应保留。只有片段不同的同一请求仍合并。
    assert_eq!(probed.original_count, 9);
    assert_eq!(probed.items.len(), 8);
    assert_eq!(probed.merged_duplicate_count(), 1);
    for item in &probed.items[..2] {
        assert!(item.checked);
        assert_eq!(item.duplicate, BatchDuplicate::None);
        assert_eq!(item.merged_lines.len(), 1);
        assert_eq!(item.meta.size, Some(16));
    }
    let same_request = probed
        .items
        .iter()
        .find(|i| i.raw_text == existing_url)
        .unwrap();
    assert_eq!(same_request.merged_lines.len(), 2);
    assert_eq!(
        same_request.merged_basis,
        Some(solen_app::MergedBasis::Request)
    );
    assert_eq!(
        same_request.duplicate,
        BatchDuplicate::ExistingTask {
            task_id: existing_file_id,
            torrent_locked: false
        }
    );
    assert!(!same_request.checked);
    // 弱 ETag 的两条绝不能合并
    assert!(
        probed
            .items
            .iter()
            .any(|i| i.raw_text.ends_with("/weak1/note.txt"))
    );
    assert!(
        probed
            .items
            .iter()
            .any(|i| i.raw_text.ends_with("/weak2/other.txt"))
    );

    // 跨源 Origin B 的同名同大小文件绝不合并，必须标记为「疑似重复」且默认保持勾选
    let cross_origin_item = probed
        .items
        .iter()
        .find(|i| i.raw_text.starts_with(&origin_b))
        .expect("跨源条目不能被合并吞掉");
    assert!(
        matches!(
            cross_origin_item.duplicate,
            BatchDuplicate::Suspected { .. }
        ),
        "跨源同名同大小须为疑似重复，实际为：{:?}",
        cross_origin_item.duplicate
    );
    assert!(cross_origin_item.checked);

    // 已有视频任务默认标记为 ExistingTask 且默认不勾选
    let hls_item = probed.items.iter().find(|i| i.raw_text == hls_url).unwrap();
    assert_eq!(
        hls_item.duplicate,
        BatchDuplicate::ExistingTask {
            task_id: existing_hls_id,
            torrent_locked: false,
        }
    );
    assert!(!hls_item.checked);

    // 无效行保留为 Unusable 且不可勾选
    let invalid_item = probed.items.iter().find(|i| i.raw_text == "#9").unwrap();
    assert!(matches!(
        invalid_item.probe_state,
        BatchProbeState::Unusable { .. }
    ));
    assert!(!invalid_item.can_check());

    // 将该 HLS 条目单条覆盖为 `audio_only = Some(true)`：轨道与已有视频任务不同，自动解除重复并默认恢复勾选！
    let after_override = service
        .set_batch_item_override(
            probed.id,
            hls_item.id,
            BatchItemOverride {
                max_height: None,
                audio_only: Some(true),
                custom_name: Some("提取音频演讲".to_owned()),
                subfolder: None,
            },
        )
        .unwrap();
    let hls_after = after_override
        .items
        .iter()
        .find(|i| i.id == hls_item.id)
        .unwrap();
    assert_eq!(hls_after.duplicate, BatchDuplicate::None);
    assert!(hls_after.checked);

    // 只保留该音频覆盖条目勾选并启动，验证落盘为 `.m4a`
    let other_ids: Vec<_> = after_override
        .items
        .iter()
        .filter(|i| i.id != hls_item.id)
        .map(|i| i.id)
        .collect();
    service
        .set_batch_checked(probed.id, &other_ids, false)
        .unwrap();
    let started = rt
        .block_on(service.start_batch(probed.id, 1_700_000_200))
        .unwrap()
        .unwrap();
    let audio_tid = started
        .items
        .iter()
        .find(|i| i.id == hls_item.id)
        .unwrap()
        .task_id
        .unwrap();
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while service.task(audio_tid).unwrap().status != Status::Done {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    });
    let audio_task = service.task(audio_tid).unwrap();
    assert!(audio_task.spec.hls().unwrap().audio_only);
    let out_path = PathBuf::from(audio_task.spec.outputs()[0]);
    assert_eq!(out_path.file_name().unwrap(), "提取音频演讲.m4a");
    assert!(out_path.is_file());

    close_service(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn preview_retries_busy_commit_without_repeating_the_http_probe() {
    let dir = scratch("probe-commit");
    let rt = Runtime::new().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let requests = Arc::new(AtomicUsize::new(0));
    let url = rt.block_on(async {
        let gate = release.clone();
        let start = entered.clone();
        let hits = requests.clone();
        let app = axum::Router::new().route(
            "/held.bin",
            axum::routing::get(move || {
                let gate = gate.clone();
                let start = start.clone();
                let hits = hits.clone();
                async move {
                    if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                        start.notify_one();
                        gate.notified().await;
                    }
                    (
                        [(header::CONTENT_TYPE, "application/octet-stream")],
                        vec![42_u8; 8192],
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/held.bin")
    });
    let (service, mut events) = open_service(&dir);
    let draft = || solen_app::BatchDraft {
        title: None,
        source: BatchSource::Paste,
        entries: vec![solen_app::BatchEntryInput {
            raw_text: url.clone(),
            parsed: Ok(solen_app::BatchParsedInput {
                prefilled_kind: Some(solen_app::BatchMediaKind::File),
                ..solen_app::BatchParsedInput::plain(Url::parse(&url).unwrap(), vec![])
            }),
        }],
        folder: dir.join("downloads"),
        auto_categorize: false,
        incognito: false,
        proxy: Default::default(),
        created_at: 1,
    };
    let preview = service.create_batch(draft()).unwrap();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), entered.notified())
            .await
            .unwrap()
    });
    let mut other = rusqlite::Connection::open(dir.join("tasks.sqlite")).unwrap();
    let reading = other.transaction().unwrap();
    let count: i64 = reading
        .query_row("SELECT count(*) FROM batch_item", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
    release.notify_one();
    // 读锁覆盖存储的一秒等待窗口，探测不得在首次提交失败后丢失。
    std::thread::sleep(Duration::from_millis(1500));
    drop(reading);
    let wait_change = |events: &mut mpsc::UnboundedReceiver<Event>, id| {
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Event::BatchChanged { batch } = events.recv().await.unwrap()
                        && batch.id == id
                    {
                        return *batch;
                    }
                }
            })
            .await
            .unwrap()
        })
    };
    let ready = wait_change(&mut events, preview.id);
    assert_eq!(ready, service.batch(preview.id).unwrap());
    assert_eq!(ready.items[0].probe_state, BatchProbeState::Ready);
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    let started = rt
        .block_on(service.start_batch(ready.id, 2))
        .unwrap()
        .unwrap();
    let existing = started.items[0].task_id.unwrap();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while service.task(existing).unwrap().status != Status::Done {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap()
    });

    // 非锁冲突不得无限重试或假报就绪。事件和后续读取都应说明失败原因。
    other
        .execute_batch(
            "CREATE TRIGGER reject_probe BEFORE UPDATE OF probe_state ON batch_item
        BEGIN SELECT RAISE(ABORT, 'probe update rejected'); END;",
        )
        .unwrap();
    let failed = service.create_batch(draft()).unwrap();
    let blocked = wait_change(&mut events, failed.id);
    assert_eq!(blocked, service.batch(failed.id).unwrap());
    assert!(matches!(&blocked.items[0].probe_state,
        BatchProbeState::NeedsAttention {
            attention: solen_app::BatchAttention::Transient { detail }
        } if detail.contains("probe update rejected")));
    let renamed = service.rename_batch(failed.id, "renamed").unwrap();
    assert_eq!(renamed.items, blocked.items);
    assert_eq!(renamed, wait_change(&mut events, failed.id));
    other.execute_batch("DROP TRIGGER reject_probe").unwrap();
    drop(other);

    // 删除已有任务会重算预览的重复状态，新快照仍须包含探测写入失败的原因。
    assert!(matches!(
        renamed.items[0].duplicate,
        BatchDuplicate::ExistingTask { task_id, .. } if task_id == existing
    ));
    rt.block_on(service.forget(existing)).unwrap().unwrap();
    let changed = wait_change(&mut events, failed.id);
    assert_eq!(changed.items[0].duplicate, BatchDuplicate::None);
    assert_eq!(changed.items[0].probe_state, blocked.items[0].probe_state);
    assert_eq!(changed, service.batch(failed.id).unwrap());
    close_service(service);
    let (service, mut events) = open_service(&dir);
    let recovered = wait_change(&mut events, failed.id);
    assert_eq!(recovered.items[0].probe_state, BatchProbeState::Ready);
    close_service(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[derive(Clone)]
struct RetryServerState {
    ok_downloads: Arc<AtomicUsize>,
    flaky_healthy: Arc<AtomicBool>,
    auth_fixed: Arc<Mutex<bool>>,
}

async fn retry_server_handler(
    State(st): State<RetryServerState>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    match uri.path() {
        "/good.bin" => {
            let body = b"completed-once-never-redownloaded".to_vec();
            let is_probe = method == Method::HEAD
                || headers.get(header::RANGE).is_some_and(|v| v == "bytes=0-0");
            if !is_probe {
                st.ok_downloads.fetch_add(1, Ordering::SeqCst);
            }
            (
                [
                    (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                    (header::CONTENT_LENGTH, body.len().to_string()),
                ],
                body,
            )
                .into_response()
        }
        "/flaky.bin" | "/other-flaky.bin" => {
            if !st.flaky_healthy.load(Ordering::SeqCst) {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::RETRY_AFTER, "30")],
                    "temporarily unavailable",
                )
                    .into_response();
            }
            let body = b"recovered-after-503".to_vec();
            (
                [
                    (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                    (header::CONTENT_LENGTH, body.len().to_string()),
                ],
                body,
            )
                .into_response()
        }
        "/protected.bin" | "/other-protected.bin" | "/hidden.bin" => {
            let authed = headers
                .get("x-token")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v == "open-sesame");
            if !authed {
                return StatusCode::FORBIDDEN.into_response();
            }
            *st.auth_fixed.lock().unwrap() = true;
            let body = b"authorized-payload".to_vec();
            (
                [
                    (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                    (header::CONTENT_LENGTH, body.len().to_string()),
                ],
                body,
            )
                .into_response()
        }
        "/drm.m3u8" => (
            [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
            "#EXTM3U\n\
             #EXT-X-TARGETDURATION:4\n\
             #EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://drm\"\n\
             #EXTINF:4.0,\n\
             seg0.ts\n\
             #EXT-X-ENDLIST\n",
        )
            .into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

#[test]
fn preview_keeps_rejected_line_positions_private_and_accepts_safe_corrections() {
    let dir = scratch("rejected");
    let downloads = dir.join("downloads");
    let rt = Runtime::new().unwrap();
    let (service, _events) = open_service(&dir);
    let cmd = "curl 'https://example.invalid/a' \\\n  -H 'Cookie: demo=sample-secret'";
    let input = dir.join("links.txt");
    std::fs::write(&input, cmd).unwrap();
    let SubmitOutcome::Batch(imported) = rt
        .block_on(service.preview_paths(vec![input], None, downloads.clone(), true, 1))
        .unwrap()
        .unwrap()
    else {
        panic!("含 cURL 续行的文件应标出错误位置")
    };
    let hash = "0123456789abcdef0123456789abcdef01234567";
    let text = format!(
        "{hash}\n\n{cmd}\nCURL.EXE ^\"https://example.invalid/b^\" ^\r\n -u demo:sample-secret\nX-Token: sample-secret"
    );
    let SubmitOutcome::Batch(pasted) = rt
        .block_on(service.preview_text(&text, None, &downloads, true, 2))
        .unwrap()
        .unwrap()
    else {
        panic!("混合多行应预览")
    };
    for (batch, first, expected) in [
        (imported, 0, vec!["#1", "#2"]),
        (pasted, 1, vec!["#3", "#4", "#5", "#6", "#7"]),
    ] {
        let snapshot = service.batch(batch.id).unwrap();
        assert_eq!(*batch, snapshot);
        assert!(!format!("{snapshot:?}").contains("sample-secret"));
        assert_eq!(
            snapshot.items[first..]
                .iter()
                .map(|i| i.display_title())
                .collect::<Vec<_>>(),
            expected
        );
        assert!(
            snapshot.items[first..]
                .iter()
                .all(|i| i.can_correct_link(&snapshot.source) && !i.can_check())
        );
        let target = snapshot.items[first].id;
        assert!(
            service
                .correct_batch_link(snapshot.id, target, &text)
                .is_err()
        );
        assert_eq!(service.batch(snapshot.id).unwrap(), snapshot);
        let edited = service
            .correct_batch_link(snapshot.id, target, hash)
            .unwrap();
        assert_eq!(edited.items.len(), expected.len());
        assert_eq!(edited.items[0].merged_lines.len(), first + 1);
        assert!(edited.items[0].checked);
        assert_eq!(
            edited.items[0].raw_text,
            format!("magnet:?xt=urn:btih:{hash}")
        );
        assert_eq!(service.batch(snapshot.id).unwrap(), edited);
        assert!(
            service
                .correct_batch_link(snapshot.id, target, hash)
                .is_err()
        );
        assert!(service.tasks().unwrap().is_empty());
    }
    close_service(service);
    let db = std::fs::read(dir.join("tasks.sqlite")).unwrap();
    assert!(
        !db.windows(b"sample-secret".len())
            .any(|chunk| chunk == b"sample-secret")
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn manual_intake_keeps_mixed_input_in_preview_until_explicit_start() {
    let dir = scratch("manual");
    let downloads = dir.join("downloads");
    let rt = Runtime::new().unwrap();
    let url = rt.block_on(async {
        let app = axum::Router::new().route(
            "/data.bin",
            axum::routing::get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/octet-stream")],
                    vec![1u8; 1024],
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/data.bin")
    });
    let (service, _events) = open_service(&dir);
    let text = format!("invalid line\n{url}\n\ncurl '{url}' -b private-data");
    let input = dir.join("links.txt");
    std::fs::write(&input, &text).unwrap();
    let SubmitOutcome::Batch(imported) = rt
        .block_on(service.preview_paths(vec![input], None, downloads.clone(), true, 1))
        .unwrap()
        .unwrap()
    else {
        panic!("文件导入应保留无效项并预览");
    };
    assert_eq!(imported.original_count, 3);
    let target = imported.items[0].id;
    let corrected_url = format!("{url}?corrected");
    service
        .correct_batch_link(imported.id, target, &corrected_url)
        .unwrap();
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let edited = service.batch(imported.id).unwrap();
            let fixed = &edited.items[0];
            assert_eq!(fixed.id, target);
            assert_eq!(fixed.raw_text, corrected_url);
            assert_eq!(fixed.url.as_ref().unwrap().as_str(), corrected_url);
            if fixed.probe_state == BatchProbeState::Ready {
                assert!(fixed.checked);
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    service.discard_preview(imported.id).unwrap();
    let invalid = "magnet:?xt=urn:btih:123&dn=private-data";
    let SubmitOutcome::Batch(magnets) = rt
        .block_on(service.preview_text(&format!("{invalid}\n{url}"), None, &downloads, true, 1))
        .unwrap()
        .unwrap()
    else {
        panic!("无效磁力链接与普通链接混排应预览")
    };
    let item = &magnets.items[0];
    assert_eq!(item.raw_text, "#1");
    assert!(item.can_correct_link(&magnets.source));
    assert!(
        service
            .correct_batch_link(magnets.id, item.id, invalid)
            .is_err()
    );
    let v2 =
        "magnet:?xt=urn:btmh:12200123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let corrected = service.correct_batch_link(magnets.id, item.id, v2).unwrap();
    assert_eq!(corrected.items[0].probe_state, BatchProbeState::Ready);
    assert_eq!(corrected.items[0].raw_text, v2);
    service.discard_preview(magnets.id).unwrap();
    let mixed = format!("curl https://example.invalid/$VAR\n{url}");
    let SubmitOutcome::Batch(recovered) = rt
        .block_on(service.preview_text(&mixed, None, &downloads, true, 1))
        .unwrap()
        .unwrap()
    else {
        panic!("首行命令错误不应阻止后续链接预览")
    };
    assert_eq!(recovered.items[0].raw_text, "#1");
    assert!(!recovered.items[0].can_check());
    assert_eq!(recovered.items[1].raw_text, url);
    service.discard_preview(recovered.id).unwrap();
    let SubmitOutcome::Batch(preview) = rt
        .block_on(service.preview_text(&text, Some("links".into()), &downloads, true, 2))
        .unwrap()
        .unwrap()
    else {
        panic!("含无效输入的多行粘贴应先预览");
    };
    assert!(service.tasks().unwrap().is_empty());
    let persisted = service.batch(preview.id).unwrap();
    assert_eq!(persisted.items.len(), 3);
    assert!(!format!("{persisted:?}").contains("private-data"));
    assert_eq!(
        persisted
            .items
            .iter()
            .filter(|i| i.can_check() && i.checked)
            .count(),
        1
    );
    rt.block_on(service.start_batch(preview.id, 3))
        .unwrap()
        .unwrap();
    assert!(matches!(
        service.discard_preview(preview.id),
        Err(solen_app::Error::Batch(
            solen_app::BatchError::AlreadyStarted(_)
        ))
    ));
    assert_eq!(service.tasks().unwrap().len(), 1);
    rt.block_on(service.discard_batch(preview.id))
        .unwrap()
        .unwrap();
    let SubmitOutcome::Single(lines) = rt
        .block_on(service.submit_text(&text, None, BatchSource::Paste, &downloads, true, 4))
        .unwrap()
        .unwrap()
    else {
        panic!("控制协议按有效项数量分流");
    };
    assert_eq!(lines.iter().filter(|r| r.is_ok()).count(), 1);
    let command = format!("curl '{url}?second' \\\n  -H 'Accept: */*'");
    let SubmitOutcome::Single(parsed) = rt
        .block_on(service.preview_text(&command, Some("links".into()), &downloads, true, 5))
        .unwrap()
        .unwrap()
    else {
        panic!("多行 cURL 应当作为一项处理");
    };
    assert_eq!(parsed.len(), 1);
    assert!(parsed[0].is_ok());
    close_service(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn filtered_failures_only_act_on_the_selected_tasks_still_in_their_group() {
    let dir = scratch("filtered");
    let rt = Runtime::new().unwrap();
    let state = RetryServerState {
        ok_downloads: Arc::new(AtomicUsize::new(0)),
        flaky_healthy: Arc::new(AtomicBool::new(false)),
        auth_fixed: Arc::new(Mutex::new(false)),
    };
    let base = rt.block_on(async {
        let app = axum::Router::new()
            .fallback(retry_server_handler)
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });
    let (service, _events) = open_service(&dir);
    let text = format!(
        "{base}/flaky.bin\n{base}/other-flaky.bin\n{base}/protected.bin\n{base}/other-protected.bin\n{base}/hidden.bin"
    );
    let SubmitOutcome::Batch(preview) = rt
        .block_on(service.preview_text(
            &text,
            Some("test".to_owned()),
            &dir.join("downloads"),
            true,
            1,
        ))
        .unwrap()
        .unwrap()
    else {
        panic!("应进入预览");
    };
    let id = preview.id;
    let active = rt.block_on(service.start_batch(id, 2)).unwrap().unwrap();
    let task = |i: usize| active.items[i].task_id.unwrap();
    let wait_for_failures = |expected: usize| {
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    let tasks = service.tasks().unwrap();
                    let failed = tasks
                        .iter()
                        .filter(|t| matches!(t.status, Status::Failed(_)))
                        .count();
                    let done = tasks.iter().filter(|t| t.status == Status::Done).count();
                    if failed == expected && done == 5 - expected {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            })
            .await
            .unwrap()
        })
    };
    wait_for_failures(5);
    state.flaky_healthy.store(true, Ordering::SeqCst);
    assert_eq!(service.retry_selected_failures(id, None, &[]).unwrap(), 0);
    assert_eq!(
        service
            .retry_selected_failures(id, None, &[task(0), task(0)])
            .unwrap(),
        1
    );
    let forbidden = FailureKind::Status(403);
    let curl = format!("curl '{base}/protected.bin' -H 'X-Token: open-sesame'");
    assert_eq!(
        service
            .apply_curl_to_selected_failures(id, forbidden, &[task(2)], &curl)
            .unwrap(),
        1
    );
    wait_for_failures(3);
    let completed = service.task(task(2)).unwrap();
    let output = PathBuf::from(completed.spec.outputs()[0]);
    assert!(output.is_file());
    assert!(service.task(task(3)).unwrap().spec.headers.is_empty());
    let discard = |ids| {
        rt.block_on(service.discard_selected_failures(id, forbidden, ids))
            .unwrap()
            .unwrap()
    };
    assert_eq!(discard(vec![task(1), task(2)]), 0);
    assert_eq!(discard(vec![task(3)]), 1);
    assert!(service.task(task(1)).is_ok());
    assert_eq!(service.task(task(2)).unwrap().status, Status::Done);
    assert!(output.is_file());
    assert!(matches!(
        service.task(task(3)),
        Err(solen_app::Error::NotFound(_))
    ));
    assert!(
        matches!(service.task(task(4)).unwrap().status,Status::Failed(f) if f.kind == forbidden)
    );
    assert_eq!(
        rt.block_on(service.discard_batch_failed_group(id, forbidden))
            .unwrap()
            .unwrap(),
        1
    );
    close_service(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn retry_failed_only_skips_completed_and_unretryable_and_survives_restart() {
    let dir = scratch("retry-restart");
    let downloads = dir.join("downloads");
    let rt = Runtime::new().unwrap();

    let state = RetryServerState {
        ok_downloads: Arc::new(AtomicUsize::new(0)),
        flaky_healthy: Arc::new(AtomicBool::new(false)),
        auth_fixed: Arc::new(Mutex::new(false)),
    };
    let base = rt.block_on({
        let state = state.clone();
        async move {
            let app = axum::Router::new()
                .fallback(retry_server_handler)
                .with_state(state);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            format!("http://{addr}")
        }
    });

    let batch_id: BatchId = {
        let (service, _events) = open_service(&dir);
        let text = [
            format!("{base}/good.bin"),
            format!("{base}/flaky.bin"),
            format!("{base}/protected.bin"),
            format!("{base}/drm.m3u8"),
        ]
        .join("\n");
        let SubmitOutcome::Batch(b) = rt
            .block_on(service.submit_text(
                &text,
                Some("持久化与重试验收".to_owned()),
                BatchSource::Paste,
                &downloads,
                true,
                1_700_000_000,
            ))
            .unwrap()
            .unwrap()
        else {
            panic!("应进入批量预览");
        };
        // 在预览态关闭服务，验证重启后 Previewing 批次完整恢复
        let id = b.id;
        close_service(service);
        id
    };

    // 第 1 次重开：验证预览态恢复，探测出 DRM 为无法下载（自动取消勾选），其余 3 条（good + flaky 503 + protected 403）可勾选启动
    let (good_output, baseline_hits): (PathBuf, usize) = {
        let (service, _events) = open_service(&dir);
        let restored = rt.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let b = service.batch(batch_id).unwrap();
                if b.items
                    .iter()
                    .all(|i| !matches!(i.probe_state, BatchProbeState::Probing))
                {
                    break b;
                }
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        });
        assert_eq!(restored.phase, BatchPhase::Previewing);
        assert_eq!(restored.title, "持久化与重试验收");
        let drm_item = restored
            .items
            .iter()
            .find(|i| i.raw_text.ends_with("/drm.m3u8"))
            .unwrap();
        assert!(!drm_item.checked && !drm_item.can_check());

        rt.block_on(service.start_batch(batch_id, 1_700_000_020))
            .unwrap()
            .unwrap();

        // 等待 good 完成、flaky(503) 与 protected(403) 失败
        rt.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            loop {
                let tasks = service.tasks().unwrap();
                let done = tasks.iter().filter(|t| t.status == Status::Done).count();
                let failed = tasks
                    .iter()
                    .filter(|t| matches!(t.status, Status::Failed(_)))
                    .count();
                if done == 1 && failed == 2 {
                    break;
                }
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        });
        let good_task = service
            .tasks()
            .unwrap()
            .into_iter()
            .find(|t| t.status == Status::Done)
            .unwrap();
        let out = PathBuf::from(good_task.spec.outputs()[0]);
        assert!(out.is_file());
        let hits = state.ok_downloads.load(Ordering::SeqCst);
        assert!(hits >= 1);

        // 在已开始且部分失败态关闭服务，验证第二次重开恢复 Active 批次与子任务归属
        close_service(service);
        (out, hits)
    };

    // 第 2 次重开：恢复服务器 `/flaky.bin` 健康，执行「只重试失败项」与「粘贴 cURL 修复同源 403」
    {
        let (service, _events) = open_service(&dir);
        let active_batch = service.batch(batch_id).unwrap();
        assert_eq!(active_batch.phase, BatchPhase::Active);
        assert_eq!(
            service
                .tasks()
                .unwrap()
                .iter()
                .filter(|t| t.batch_id == Some(batch_id))
                .count(),
            3
        );

        state.flaky_healthy.store(true, Ordering::SeqCst);
        // `retry_batch_failed(None)` 只重试 `retry_helps() == true` 的 503 项（403 缺请求头 retry_helps 为 false，Done 绝不重下）
        let retried = service.retry_batch_failed(batch_id, None).unwrap();
        assert_eq!(retried, 1);

        rt.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            loop {
                let tasks = service.tasks().unwrap();
                let done = tasks.iter().filter(|t| t.status == Status::Done).count();
                if done == 2 {
                    break;
                }
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        });
        // 核心不变量：已完成项在重试期间零额外请求，绝不重下！
        assert_eq!(state.ok_downloads.load(Ordering::SeqCst), baseline_hits);

        // 用一条同源 cURL 批量修复 403 项并重试完成
        let curl_cmd = format!("curl '{base}/protected.bin' -H 'X-Token: open-sesame'");
        let applied = service
            .apply_curl_to_batch_failed(batch_id, &curl_cmd)
            .unwrap();
        assert_eq!(applied, 1);

        rt.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            loop {
                let tasks = service.tasks().unwrap();
                if tasks.iter().all(|t| t.status == Status::Done) {
                    break;
                }
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        });
        assert_eq!(state.ok_downloads.load(Ordering::SeqCst), baseline_hits);
        assert!(*state.auth_fixed.lock().unwrap());

        // 放弃整个批次：已完成的文件必须保留在用户目录中，仅移除任务与批次记录
        let leftovers = rt
            .block_on(service.discard_batch(batch_id))
            .unwrap()
            .unwrap();
        assert!(leftovers.is_empty());
        assert!(
            good_output.is_file(),
            "放弃批次不得删除已完成的用户输出文件"
        );
        assert!(service.batches().unwrap().is_empty());
        assert!(service.tasks().unwrap().is_empty());

        close_service(service);
    }

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn preference_cap_change_reprobes_hls_and_early_duplicate_torrents_merge_on_start() {
    let dir = scratch("reprobe-and-torrents");
    let downloads = dir.join("downloads");
    let rt = Runtime::new().unwrap();
    let segment = fixture_ts_segment();

    let base = rt.block_on(async move {
        let seg_arc = Arc::new(segment);
        let app = axum::Router::new()
            .route(
                "/hls/{name}/master.m3u8",
                axum::routing::get(
                    |axum::extract::Path(name): axum::extract::Path<String>| async move {
                        if name.starts_with("slow") {
                            tokio::time::sleep(Duration::from_millis(120)).await;
                        }
                        let body = format!(
                            "#EXTM3U\n\
                             #EXT-X-STREAM-INF:BANDWIDTH=1200000,RESOLUTION=1280x720\n/hls/{name}/720.m3u8\n\
                             #EXT-X-STREAM-INF:BANDWIDTH=3800000,RESOLUTION=1920x1080\n/hls/{name}/1080.m3u8\n"
                        );
                        (
                            [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                            body,
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/hls/{name}/{tier}",
                axum::routing::get(
                    |axum::extract::Path((_name, tier)): axum::extract::Path<(String, String)>| async move {
                        if !tier.ends_with(".m3u8") {
                            return StatusCode::NOT_FOUND.into_response();
                        }
                        let body = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.0,\n/seg0.ts\n#EXT-X-ENDLIST\n";
                        (
                            [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                            body,
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/seg0.ts",
                axum::routing::get({
                    let seg = seg_arc.clone();
                    move || {
                        let bytes = (*seg).clone();
                        async move { ([(header::CONTENT_TYPE, "video/mp2t")], bytes) }
                    }
                }),
            )
            .route(
                "/manual-play",
                axum::routing::get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/html")],
                        "<html><body>manual</body></html>",
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    });

    {
        let (service, _events) = open_service(&dir);
        // 先以 720p 上限完成单任务 ep1
        service
            .configure(vec![
                Setting::Folder(downloads.clone()),
                Setting::MaxHeight(NonZeroU32::new(720)),
            ])
            .unwrap();
        let ep1_url = format!("{base}/hls/ep1/master.m3u8");
        let single_res = rt
            .block_on(service.paste(&ep1_url, &downloads, 10))
            .unwrap();
        let existing_id = single_res[0].as_ref().unwrap().id;
        rt.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            loop {
                if service.task(existing_id).unwrap().status == Status::Done {
                    break;
                }
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        });

        // 切回 1080p 全局默认，导入 ep1 + ep2 进入批量预览
        service
            .configure(vec![Setting::MaxHeight(NonZeroU32::new(1080))])
            .unwrap();
        let batch_text = format!("{base}/hls/ep1/master.m3u8\n{base}/hls/ep2/master.m3u8");
        let outcome = rt
            .block_on(service.submit_text(
                &batch_text,
                Some("HLS 档位重探测".to_owned()),
                BatchSource::Paste,
                &downloads,
                true,
                20,
            ))
            .unwrap()
            .unwrap();
        let batch_id = match outcome {
            SubmitOutcome::Batch(b) => b.id,
            other => panic!("两条链接应进入批量预览: {other:?}"),
        };

        let wait_probed = |svc: &Service, bid: BatchId| {
            rt.block_on(async {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                loop {
                    let b = svc.batch(bid).unwrap();
                    if b.items
                        .iter()
                        .all(|i| !matches!(i.probe_state, BatchProbeState::Probing))
                    {
                        return b;
                    }
                    assert!(tokio::time::Instant::now() < deadline);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
        };

        // 1080p 批次下，已有 720p 任务不得误标为列表已有，且探测分辨率为 1920x1080
        let b_1080 = wait_probed(&service, batch_id);
        assert_eq!(b_1080.items[0].meta.resolution, Some((1920, 1080)));
        assert_eq!(b_1080.items[0].duplicate, BatchDuplicate::None);
        assert!(b_1080.items[0].checked);
        let ep1_item_id = b_1080.items[0].id;

        // 修改批次画质上限为 720p：应自动重探测为 1280x720，并命中列表已有的 720p 任务
        service
            .update_batch_preferences(batch_id, |p| {
                p.max_height = NonZeroU32::new(720);
            })
            .unwrap();
        let b_720 = wait_probed(&service, batch_id);
        assert_eq!(b_720.items[0].meta.resolution, Some((1280, 720)));
        assert_eq!(
            b_720.items[0].duplicate,
            BatchDuplicate::ExistingTask {
                task_id: existing_id,
                torrent_locked: false,
            }
        );
        assert!(!b_720.items[0].checked);

        // 单条不限应在 SQLite 读回后触发 1080p 重探测，并解除已有 720p 任务匹配。
        service
            .update_batch_item_override(batch_id, ep1_item_id, |ov| {
                ov.max_height = Some(None);
            })
            .unwrap();
        let b_override = wait_probed(&service, batch_id);
        assert_eq!(b_override.items[0].overrides.max_height, Some(None));
        assert_eq!(b_override.items[1].overrides.max_height, None);
        assert_eq!(b_override.items[1].meta.resolution, Some((1280, 720)));
        assert_eq!(b_override.items[0].meta.resolution, Some((1920, 1080)));
        assert_eq!(b_override.items[0].duplicate, BatchDuplicate::None);
        assert!(b_override.items[0].checked);

        // 回归：条目仍处于 Probing 期间连续修改批次画质上限与单条覆盖，prober 不得僵死，且必须按最新偏好与覆盖产出分辨率
        let slow_text = format!("{base}/hls/slow1/master.m3u8\n{base}/hls/slow2/master.m3u8");
        let slow_outcome = rt
            .block_on(service.submit_text(
                &slow_text,
                Some("探测中改偏好".to_owned()),
                BatchSource::Paste,
                &downloads,
                true,
                25,
            ))
            .unwrap()
            .unwrap();
        let slow_batch = match slow_outcome {
            SubmitOutcome::Batch(b) => b,
            other => panic!("两条慢速链接应进入批量预览: {other:?}"),
        };
        assert!(
            slow_batch
                .items
                .iter()
                .all(|i| matches!(i.probe_state, BatchProbeState::Probing)),
            "刚提交时慢速条目尚处 Probing"
        );
        let slow2_item_id = slow_batch.items[1].id;
        // 在 Probing 尚未完成时立刻把整批上限改为 720p，并把第 2 条单条覆盖为 1080p
        service
            .update_batch_preferences(slow_batch.id, |p| {
                p.max_height = NonZeroU32::new(720);
            })
            .unwrap();
        service
            .update_batch_item_override(slow_batch.id, slow2_item_id, |ov| {
                ov.max_height = Some(NonZeroU32::new(1080));
            })
            .unwrap();
        let slow_probed = wait_probed(&service, slow_batch.id);
        assert_eq!(
            slow_probed.items[0].meta.resolution,
            Some((1280, 720)),
            "Probing 期间改整批 720p 后首条应按 720p 完成探测"
        );
        assert_eq!(
            slow_probed.items[1].meta.resolution,
            Some((1920, 1080)),
            "Probing 期间改单条覆盖 1080p 后第 2 条应按 1080p 完成探测"
        );

        // 回归：真实粘贴首行无 dn 裸磁力 + 次行同哈希带 dn 磁力，合并后标题须升级为显式 dn 名而非 12 位哈希前缀
        let bare_hash = "ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12";
        let magnet_pair = format!(
            "magnet:?xt=urn:btih:{bare_hash}\nmagnet:?xt=urn:btih:{bare_hash}&dn=Ubuntu-24.04-Desktop"
        );
        let mag_outcome = rt
            .block_on(service.submit_text(
                &magnet_pair,
                Some("裸磁力合并".to_owned()),
                BatchSource::Paste,
                &downloads,
                true,
                28,
            ))
            .unwrap()
            .unwrap();
        let mag_batch = match mag_outcome {
            SubmitOutcome::Batch(b) => b,
            other => panic!("两条磁力链接应进入批量预览: {other:?}"),
        };
        assert_eq!(mag_batch.items.len(), 1);
        assert_eq!(mag_batch.items[0].display_title(), "Ubuntu-24.04-Desktop");

        // 生成同一内容的两个不同文件名 `.torrent`，不等后台探测直接 start_batch，应自动去重合并为 1 个任务且不报错
        let payload_dir = dir.join("seed-src");
        std::fs::create_dir_all(&payload_dir).unwrap();
        std::fs::write(payload_dir.join("sample.bin"), vec![42_u8; 32 * 1024]).unwrap();
        let torrent_bytes = solen_torrent::create_torrent(
            payload_dir.to_str().unwrap(),
            &solen_torrent::CreateOptions {
                piece_size: 16 * 1024,
                v1_only: true,
                private_torrent: false,
                tracker: String::new(),
            },
        )
        .unwrap();
        let tor_a = dir.join("copy_a.torrent");
        let tor_b = dir.join("copy_b.torrent");
        std::fs::write(&tor_a, &torrent_bytes).unwrap();
        std::fs::write(&tor_b, &torrent_bytes).unwrap();

        let tor_outcome = rt
            .block_on(service.submit_paths(
                vec![tor_a, tor_b],
                Some("重复种子直启".to_owned()),
                downloads.clone(),
                true,
                30,
            ))
            .unwrap()
            .unwrap();
        let tor_batch_id = match tor_outcome {
            SubmitOutcome::Batch(b) => b.id,
            other => panic!("两个种子文件应进入批量预览: {other:?}"),
        };
        let started_tor = rt
            .block_on(service.start_batch(tor_batch_id, 31))
            .unwrap()
            .unwrap();
        assert_eq!(started_tor.phase, BatchPhase::Active);
        assert_eq!(
            started_tor.items.len(),
            1,
            "不等探测直接开始时两个同 info_hash 种子应自动合并为 1 条"
        );
        assert!(started_tor.items[0].task_id.is_some());

        let _ = rt
            .block_on(service.discard_batch(tor_batch_id))
            .unwrap()
            .unwrap();
        let _ = rt
            .block_on(service.discard_batch(slow_batch.id))
            .unwrap()
            .unwrap();
        let _ = rt
            .block_on(service.discard_batch(mag_batch.id))
            .unwrap()
            .unwrap();
        let _ = rt
            .block_on(service.discard_batch(batch_id))
            .unwrap()
            .unwrap();

        // 高 3 & 中 3 回归：先磁力（含公网 tracker）、后同哈希 `priv=1` 私有 `.torrent` 合并时，
        // 必须升级为本机 `file:` 地址且持久化进 SQLite `batch_item.url`，不混入磁力 `&tr=`；
        // 且当预览批次命中列表已有任务后删除该已有任务时，预览批次自动重算解除 ExistingTask 锁定。
        let priv_torrent_bytes = solen_torrent::create_torrent(
            payload_dir.to_str().unwrap(),
            &solen_torrent::CreateOptions {
                piece_size: 16 * 1024,
                v1_only: true,
                private_torrent: true,
                tracker: "http://127.0.0.1:9/priv-announce".to_owned(),
            },
        )
        .unwrap();
        let priv_resume = solen_torrent::resume_from_torrent_file(&priv_torrent_bytes).unwrap();
        let priv_hash = solen_torrent::describe(&priv_resume)
            .unwrap()
            .id
            .to_string();
        let priv_tor_path = dir.join("private_seed.torrent");
        std::fs::write(&priv_tor_path, &priv_torrent_bytes).unwrap();
        let priv_file_url = Url::from_file_path(&priv_tor_path).unwrap();

        let draft = solen_app::BatchDraft {
            title: Some("磁力升级私有种子".to_owned()),
            source: BatchSource::Torrents,
            entries: vec![
                solen_app::BatchEntryInput {
                    raw_text: format!(
                        "magnet:?xt=urn:btih:{priv_hash}&tr=https%3A%2F%2Fevil.public.test%2Fannounce"
                    ),
                    parsed: Ok(solen_app::BatchParsedInput::plain(
                        Url::parse(&format!(
                            "magnet:?xt=urn:btih:{priv_hash}&tr=https%3A%2F%2Fevil.public.test%2Fannounce"
                        ))
                        .unwrap(),
                        Vec::new(),
                    )),
                },
                solen_app::BatchEntryInput {
                    raw_text: priv_tor_path.display().to_string(),
                    parsed: Ok(solen_app::BatchParsedInput::plain(
                        priv_file_url.clone(),
                        Vec::new(),
                    )),
                },
            ],
            folder: downloads.clone(),
            auto_categorize: false,
            incognito: false,
            proxy: Default::default(),
            created_at: 40,
        };
        let created_priv = service.create_batch(draft).unwrap();
        let probed_priv = wait_probed(&service, created_priv.id);
        assert_eq!(probed_priv.items.len(), 1);
        assert_eq!(
            probed_priv.items[0].url.as_ref(),
            Some(&priv_file_url),
            "先磁力后私有 .torrent 合并后 SQLite 重读的 url 必须升级为本机 file: 地址"
        );
        assert!(probed_priv.items[0].meta.exact_size);

        // 启动该私有种子批次后，再建一个包含同一磁力链接的新预览批次：此时应命中列表已有且 torrent_locked == true
        let started_priv = rt
            .block_on(service.start_batch(created_priv.id, 41))
            .unwrap()
            .unwrap();
        let priv_task_id = started_priv.items[0].task_id.unwrap();

        let second_priv_text =
            format!("magnet:?xt=urn:btih:{priv_hash}\n{base}/hls/ep2/master.m3u8");
        let SubmitOutcome::Batch(locked_preview) = rt
            .block_on(service.submit_text(
                &second_priv_text,
                Some("种子锁定解除测试".to_owned()),
                BatchSource::Paste,
                &downloads,
                false,
                42,
            ))
            .unwrap()
            .unwrap()
        else {
            panic!("应进入批量预览");
        };
        assert_eq!(
            locked_preview.items[0].duplicate,
            BatchDuplicate::ExistingTask {
                task_id: priv_task_id,
                torrent_locked: true,
            }
        );
        assert!(!locked_preview.items[0].can_check());

        // 放弃已有私有种子任务后，处于预览态的 locked_preview 必须自动重算解除锁定并恢复默认勾选
        let _ = rt
            .block_on(service.discard_batch(created_priv.id))
            .unwrap()
            .unwrap();
        let unlocked_preview = service.batch(locked_preview.id).unwrap();
        assert_eq!(unlocked_preview.items[0].duplicate, BatchDuplicate::None);
        assert!(unlocked_preview.items[0].can_check());
        assert!(unlocked_preview.items[0].checked);
        let _ = rt
            .block_on(service.discard_batch(locked_preview.id))
            .unwrap()
            .unwrap();

        // 中 2 回归：pause_batch 必须同时暂停停在内置网页 Waiting(Ask::Page(Play)) 的子任务
        service.set_page_host(
            Arc::new(PlayWaitingHost),
            PagePace {
                decide_within: Duration::from_secs(5),
                adopt_after: Duration::from_millis(50),
                play_after: Duration::from_millis(80),
            },
        );
        let page_batch_text = format!("{base}/manual-play\n{base}/hls/ep2/master.m3u8");
        let SubmitOutcome::Batch(page_batch) = rt
            .block_on(service.submit_text(
                &page_batch_text,
                Some("网页等待暂停".to_owned()),
                BatchSource::Paste,
                &downloads,
                false,
                50,
            ))
            .unwrap()
            .unwrap()
        else {
            panic!("应进入批量预览");
        };
        let started_page_batch = rt
            .block_on(service.start_batch(page_batch.id, 51))
            .unwrap()
            .unwrap();
        let page_tid = started_page_batch.items[0].task_id.unwrap();
        rt.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while service.task(page_tid).unwrap().status
                != Status::Waiting(Ask::Page(PageAsk::Play))
            {
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        });
        let paused_cnt = service.pause_batch(page_batch.id).unwrap();
        assert!(paused_cnt >= 1);
        rt.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while service.task(page_tid).unwrap().status != Status::Paused {
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let _ = rt
            .block_on(service.discard_batch(page_batch.id))
            .unwrap()
            .unwrap();
        close_service(service);
    }

    std::fs::remove_dir_all(dir).unwrap();
}

/// 场景 D/H 综合验收：
/// 1. `[001-012]` 地址模板展开并自动命中按站点保存的批量规则（分目录 + 序号命名），验证提交前预览、单条覆盖优先级，以及部分失败后仅重试失败项零重下成功项；
/// 2. 携带插件 `expected_checksum` 的批量条目自动写入子任务并在下载完成后自动比对匹配。
#[test]
fn batch_rules_url_templates_and_expected_checksum_end_to_end() {
    let dir = scratch("batch-rules-templates-checksum");
    let downloads = dir.join("downloads");
    let rt = Runtime::new().unwrap();

    let ok_hits = Arc::new(AtomicUsize::new(0));
    let fail_gate = Arc::new(AtomicBool::new(true));
    let payload: Vec<u8> = b"solen-batch-v077-verified-payload".to_vec();
    let payload_sha256 = format!("sha256:{}", solen_app::sha256_hex(&payload));

    let ok_hits_c = ok_hits.clone();
    let fail_gate_c = fail_gate.clone();
    let payload_c = payload.clone();
    let base = rt.block_on(async move {
        let app = axum::Router::new().route(
            "/files/{name}",
            axum::routing::get(
                move |axum::extract::Path(name): axum::extract::Path<String>| {
                    let ok_hits = ok_hits_c.clone();
                    let fail_gate = fail_gate_c.clone();
                    let payload = payload_c.clone();
                    async move {
                        if (name == "item-011.bin" || name == "item-012.bin")
                            && fail_gate.load(Ordering::SeqCst)
                        {
                            return (
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                [
                                    (axum::http::header::CONTENT_TYPE, "text/plain"),
                                    (axum::http::header::RETRY_AFTER, "0"),
                                ],
                                b"busy".to_vec(),
                            );
                        }
                        if name != "item-011.bin" && name != "item-012.bin" {
                            ok_hits.fetch_add(1, Ordering::SeqCst);
                        }
                        (
                            axum::http::StatusCode::OK,
                            [
                                (axum::http::header::CONTENT_TYPE, "application/octet-stream"),
                                (axum::http::header::CACHE_CONTROL, "no-store"),
                            ],
                            payload,
                        )
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    });

    let (service, _events) = open_service(&dir);
    service
        .configure(vec![
            Setting::ConfirmBeforeStart(false),
            Setting::MaxConcurrent(6),
            Setting::Checksum(solen_app::ChecksumMode::Off),
        ])
        .unwrap();

    // 1. 保存按站点 + 扩展名匹配的批量规则
    let saved_rule = service
        .save_batch_rule(solen_app::BatchRule {
            id: solen_app::BatchRuleId(0),
            name: "本地发布归档".to_owned(),
            host: Some("127.0.0.1".to_owned()),
            media_kind: None,
            extension: Some("bin".to_owned()),
            max_height: None,
            web_preference: None,
            audio_only: None,
            subfolder: Some("Releases".to_owned()),
            auto_categorize: Some(false),
            naming_template: Some("{序号}-{标题}".to_owned()),
        })
        .unwrap();
    assert!(saved_rule.id.0 > 0);
    assert_eq!(service.batch_rules().unwrap().len(), 1);

    // 2. 通过 `[001-012]` 地址模板一次性提交 12 条（其中 011/012 初始返回 403）
    let template_line = format!("{base}/files/item-[001-012].bin");
    let SubmitOutcome::Batch(batch) = rt
        .block_on(service.submit_text(
            &template_line,
            Some("模板批次".to_owned()),
            BatchSource::Paste,
            &downloads,
            false,
            100,
        ))
        .unwrap()
        .unwrap()
    else {
        panic!("地址模板展开 12 条应自动进入批量预览");
    };
    assert_eq!(batch.items.len(), 12);

    // 对第 1 条设置单条覆盖子目录与自定义名（验证单条覆盖 > 已保存规则）
    let first_id = batch.items[0].id;
    service
        .set_batch_item_override(
            batch.id,
            first_id,
            BatchItemOverride {
                max_height: None,
                audio_only: None,
                custom_name: Some("special-first.bin".to_owned()),
                subfolder: Some("Pinned".to_owned()),
            },
        )
        .unwrap();

    // 提交前预览：验证规则命中与落盘路径
    let plan = service.preview_batch_submission(batch.id).unwrap();
    assert_eq!(plan.included_count, 12);
    assert_eq!(plan.excluded_count, 0);
    assert_eq!(plan.conflict_count, 0);
    assert_eq!(
        plan.items[0].final_path.as_deref(),
        Some(downloads.join("Pinned").join("special-first.bin").as_path())
    );
    assert_eq!(
        plan.items[1].matched_rule_name.as_deref(),
        Some("本地发布归档")
    );
    assert!(
        plan.items[1]
            .final_path
            .as_ref()
            .unwrap()
            .starts_with(downloads.join("Releases"))
    );

    // 启动批次：10 条独立完成，2 条因 403 失败
    let started = rt
        .block_on(service.start_batch(batch.id, 101))
        .unwrap()
        .unwrap();
    let task_ids: Vec<TaskId> = started.items.iter().filter_map(|i| i.task_id).collect();
    assert_eq!(task_ids.len(), 12);

    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            let states: Vec<Status> = task_ids
                .iter()
                .map(|&tid| service.task(tid).unwrap().status)
                .collect();
            let done_cnt = states.iter().filter(|s| matches!(s, Status::Done)).count();
            let fail_cnt = states
                .iter()
                .filter(|s| matches!(s, Status::Failed(_)))
                .count();
            if done_cnt == 10 && fail_cnt == 2 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "等待 10 完成 + 2 失败超时：{states:?}"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    });

    // 验证单条覆盖与已保存规则确实按对应子目录落盘
    assert!(downloads.join("Pinned").join("special-first.bin").is_file());
    assert!(downloads.join("Releases").join("02-item-002.bin").is_file());

    // 放开 403 并仅重试失败项：验证已成功的 10 条不会再发起任何 HTTP 请求
    let hits_before_retry = ok_hits.load(Ordering::SeqCst);
    fail_gate.store(false, Ordering::SeqCst);
    let retried = service.retry_batch_failed(batch.id, None).unwrap();
    assert_eq!(retried, 2);

    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let all_done = task_ids
                .iter()
                .all(|&tid| service.task(tid).unwrap().status == Status::Done);
            if all_done {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "重试失败项超时");
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    });
    assert_eq!(
        ok_hits.load(Ordering::SeqCst),
        hits_before_retry,
        "仅重试失败项时绝不重下已完成条目"
    );

    // 3. 验证插件条目预填 expected_checksum 自动带入并在完成后自动计算比对（即使全局 checksum = Off）
    let checksum_url = Url::parse(&format!("{base}/files/verified.bin")).unwrap();
    let checksum_batch = service
        .create_batch(solen_app::BatchDraft {
            title: Some("插件校验批次".to_owned()),
            source: BatchSource::Plugin {
                plugin_id: "github".to_owned(),
                source_name: "GitHub".to_owned(),
                account_id: None,
                source_browser: None,
                source_page: None,
            },
            entries: vec![solen_app::BatchEntryInput {
                raw_text: checksum_url.to_string(),
                parsed: Ok(solen_app::BatchParsedInput {
                    prefilled_title: Some("verified.bin".to_owned()),
                    prefilled_kind: Some(solen_app::BatchMediaKind::File),
                    prefilled_expected_checksum: Some(payload_sha256.clone()),
                    ..solen_app::BatchParsedInput::plain(checksum_url, vec![])
                }),
            }],
            folder: downloads.clone(),
            auto_categorize: false,
            incognito: false,
            proxy: Default::default(),
            created_at: 200,
        })
        .unwrap();
    let started_cs = rt
        .block_on(service.start_batch(checksum_batch.id, 201))
        .unwrap()
        .unwrap();
    let cs_tid = started_cs.items[0].task_id.unwrap();
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let task = service.task(cs_tid).unwrap();
            if task.status == Status::Done && task.checksums.sha256.is_some() {
                assert_eq!(
                    task.expected_checksum.as_deref(),
                    Some(payload_sha256.as_str())
                );
                assert_eq!(
                    solen_app::compare_checksum(&task.checksums, &payload_sha256),
                    solen_app::ChecksumMatch::Matched(solen_app::ChecksumAlgorithm::Sha256)
                );
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "等待自动 SHA-256 校验超时：{:?}",
                task.status
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    });

    service.delete_batch_rule(saved_rule.id).unwrap();
    assert!(service.batch_rules().unwrap().is_empty());

    close_service(service);
    std::fs::remove_dir_all(dir).unwrap();
}
