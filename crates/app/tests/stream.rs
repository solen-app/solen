//! 本地 HTTP Range 边下边播端到端测试：
//! - 仅绑定 `127.0.0.1` + 单任务随机令牌鉴权（非法令牌 404、非法方法 405、越界 Range 416、移除后吊销）；
//! - 顺序 BT 视频边下边播（自动开启顺序下载与首尾块优先、按 Range 字节偏移实时提升分片优先级、最终落盘哈希 100% 准确）；
//! - 直链大视频（`Kind::File`）边下边播（命中已落盘区间零重下 + 未落盘区间只读直通 Range 补拉、绝不破坏落盘完整性与最终 SHA-256 核验）。

use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State as AxumState;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use hs_m3u8_core::Url;
use sha2::{Digest as _, Sha256};
use solen_app::{Event, Seeding, Service, Status, Store, TaskId, TorrentNetwork};
use solen_torrent::{AddOptions, CreateOptions, Session, SessionConfig, State, create_torrent};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

fn test_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("app-stream")
        .join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn payload(len: usize, seed: u32) -> Vec<u8> {
    (0..len)
        .map(|i| ((i as u32).wrapping_add(seed).wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect()
}

fn sha256_bytes(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn open_service(store_path: &Path) -> (Service, mpsc::UnboundedReceiver<Event>) {
    Service::new(
        Store::open(store_path).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        solen_app::PluginConfig::without_plugins(std::env::temp_dir().join("solen-no-plugins")),
    )
    .unwrap()
}

async fn wait_status(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId, target: Status) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    loop {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("等待任务状态超时")
            .expect("事件通道提前关闭");
        if let Event::Changed { task } = ev
            && task.id == id
            && task.status == target
        {
            return;
        }
    }
}

/// 1. 顺序 BT 视频边下边播：校验 127.0.0.1 绑定、单任务随机令牌、非法请求拒绝、首/中/尾 Range 读取与最终落盘完整性。
#[test]
fn bt_video_local_http_range_stream_and_security_boundaries() {
    let dir = test_dir("bt-stream");
    let seed_dir = dir.join("seed");
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&seed_dir).unwrap();
    std::fs::create_dir_all(&downloads).unwrap();

    let video_bytes = payload(256 * 1024, 99);
    let video_sha = sha256_bytes(&video_bytes);
    let src_video = seed_dir.join("feature.mp4");
    std::fs::write(&src_video, &video_bytes).unwrap();

    let torrent_bytes = create_torrent(
        src_video.to_str().unwrap(),
        &CreateOptions {
            piece_size: 16 << 10,
            v1_only: true,
            private_torrent: false,
            tracker: String::new(),
        },
    )
    .unwrap();
    let resume = solen_torrent::resume_from_torrent_file(&torrent_bytes).unwrap();
    let info_hash = solen_torrent::describe(&resume).unwrap().id;

    let seeder = Session::new(&SessionConfig {
        listen_interfaces: "127.0.0.1:0".into(),
        dht: false,
        dht_bootstrap_nodes: String::new(),
        upnp: false,
        natpmp: false,
        lsd: false,
        user_agent: "solen-stream-seeder".into(),
        peer_fingerprint: "-SL0000-".into(),
        upload_limit: 0,
        download_limit: 0,
        proxy: Default::default(),
        outgoing_utp: true,
        state: Vec::new(),
    })
    .unwrap();
    seeder
        .add_resume(
            &resume,
            &info_hash,
            seed_dir.to_str().unwrap(),
            AddOptions {
                trust_pieces: false,
                paused: false,
                upload_only: false,
                sequential: false,
                prioritize_first_last: false,
            },
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while seeder.status(&info_hash).unwrap().state() != Some(State::Seeding)
        || seeder.listen_port() == 0
    {
        assert!(Instant::now() < deadline, "seeder 未就绪");
        seeder.pop_alerts(100).unwrap();
    }

    let rt = Runtime::new().unwrap();
    let (service, mut events) = open_service(&dir.join("tasks.sqlite"));
    service.set_seeding(Seeding::Off).unwrap();

    let uri = format!(
        "magnet:?xt=urn:btih:{info_hash}&x.pe=127.0.0.1:{}",
        seeder.listen_port()
    );
    let pasted = rt.block_on(service.paste(&uri, &downloads, 1000)).unwrap();
    let task_id = pasted[0].as_ref().unwrap().id;
    // 单文件种子自动开始 Running
    rt.block_on(wait_status(&mut events, task_id, Status::Running));

    // 等待种子加入会话后立刻获取边下边播地址
    let target = {
        let dl = Instant::now() + Duration::from_secs(15);
        loop {
            match service.stream_url(task_id, None) {
                Ok(t) => break t,
                Err(_) if Instant::now() < dl => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => panic!("获取 BT 边下边播地址失败：{e}"),
            }
        }
    };
    assert!(target.url.starts_with("http://127.0.0.1:"));
    assert_eq!(target.mime, "video/mp4");
    assert_eq!(target.total_bytes, video_bytes.len() as u64);

    // 边下边播应自动开启顺序下载与首尾块优先
    let task_now = service
        .tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.id == task_id)
        .unwrap();
    let spec = task_now.spec.torrent().unwrap();
    assert!(spec.sequential && spec.prioritize_first_last);

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    rt.block_on(async {
        // 1) 安全校验：错误令牌返回 404，POST 返回 405，越界 Range 返回 416
        let bad_url = target.url.replace("/stream/", "/stream/deadbeef");
        assert_eq!(
            client.get(&bad_url).send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            client.post(&target.url).send().await.unwrap().status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        let oob = client
            .get(&target.url)
            .header(header::RANGE, format!("bytes={}-", video_bytes.len()))
            .send()
            .await
            .unwrap();
        assert_eq!(oob.status(), StatusCode::RANGE_NOT_SATISFIABLE);

        // 2) HEAD 探测返回 Accept-Ranges 与 Content-Length
        let head = client.head(&target.url).send().await.unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.headers().get(header::ACCEPT_RANGES).unwrap(), "bytes");

        // 3) 首部（header）、尾部（moov）与中部随机 seek 均准确返回 206 且逐字节一致
        for (s, e) in [
            (0usize, 4095usize),
            (video_bytes.len() - 4096, video_bytes.len() - 1),
            (131_072, 147_455),
        ] {
            let resp = client
                .get(&target.url)
                .header(header::RANGE, format!("bytes={s}-{e}"))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
            let got = resp.bytes().await.unwrap();
            assert_eq!(got.as_ref(), &video_bytes[s..=e]);
        }
    });

    // 等待下载完成并核验最终落盘 SHA-256 100% 准确
    let current = service
        .tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.id == task_id)
        .unwrap();
    if current.status != Status::Done {
        rt.block_on(wait_status(&mut events, task_id, Status::Done));
    }
    let disk = std::fs::read(downloads.join("feature.mp4")).unwrap();
    assert_eq!(sha256_bytes(&disk), video_sha);

    // 移除任务后令牌应立即吊销返回 404
    rt.block_on(service.forget(task_id)).unwrap().unwrap();
    rt.block_on(async {
        assert_eq!(
            client.get(&target.url).send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    });

    service.close().unwrap();
    drop(seeder);
}

#[derive(Clone)]
struct MockRangeState {
    data: Arc<Vec<u8>>,
    hits: Arc<AtomicUsize>,
}

async fn mock_range_handler(
    AxumState(state): AxumState<MockRangeState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    state.hits.fetch_add(1, Ordering::Relaxed);
    let total = state.data.len();
    if let Some(raw) = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
        && let Some(spec) = raw.strip_prefix("bytes=")
        && let Some((s, e)) = spec.split_once('-')
        && let Ok(start) = s.parse::<usize>()
    {
        let end = e
            .parse::<usize>()
            .ok()
            .map_or(total - 1, |v| v.min(total - 1));
        if start < total && start <= end {
            let body = state.data[start..=end].to_vec();
            return (
                StatusCode::PARTIAL_CONTENT,
                [
                    (header::CONTENT_TYPE, "video/mp4".to_owned()),
                    (header::ACCEPT_RANGES, "bytes".to_owned()),
                    (
                        header::CONTENT_RANGE,
                        format!("bytes {start}-{end}/{total}"),
                    ),
                    (header::ETAG, "\"v1-direct-video\"".to_owned()),
                ],
                body,
            );
        }
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "video/mp4".to_owned()),
            (header::ACCEPT_RANGES, "bytes".to_owned()),
            (header::CONTENT_RANGE, String::new()),
            (header::ETAG, "\"v1-direct-video\"".to_owned()),
        ],
        state.data.as_ref().clone(),
    )
}

/// 2. 直链大视频（`Kind::File`）边下边播：部分已落盘命中本地磁盘，未落盘区间只读直通 Range 补拉，绝不破坏最终 SHA-256。
#[test]
fn direct_file_video_range_stream_preserves_integrity_and_final_hash() {
    let dir = test_dir("direct-stream");
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let video_bytes = Arc::new(payload(256 * 1024, 123));
    let video_sha = sha256_bytes(&video_bytes);
    let hits = Arc::new(AtomicUsize::new(0));
    let rt = Runtime::new().unwrap();

    let (addr, _server_handle) = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/clip.mp4", get(mock_range_handler))
            .with_state(MockRangeState {
                data: video_bytes.clone(),
                hits: hits.clone(),
            });
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, handle)
    });

    let (service, mut events) = open_service(&dir.join("tasks.sqlite"));

    let url = Url::parse(&format!("http://{addr}/clip.mp4")).unwrap();
    let pasted = rt
        .block_on(service.paste(url.as_str(), &downloads, 1000))
        .unwrap();
    let task_id = pasted[0].as_ref().unwrap().id;
    // 无歧义单文件直链自动开始并完成
    rt.block_on(wait_status(&mut events, task_id, Status::Done));

    let target = service.stream_url(task_id, None).unwrap();
    assert!(target.url.starts_with("http://127.0.0.1:"));
    assert_eq!(target.mime, "video/mp4");
    assert_eq!(target.total_bytes, video_bytes.len() as u64);

    let hits_before = hits.load(Ordering::Relaxed);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    rt.block_on(async {
        let resp = client
            .get(&target.url)
            .header(header::RANGE, "bytes=1024-8191")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp.bytes().await.unwrap().as_ref(),
            &video_bytes[1024..8192]
        );
    });
    assert_eq!(
        hits.load(Ordering::Relaxed),
        hits_before,
        "已落盘成品读取不应触发上游网络请求"
    );
    let disk = std::fs::read(downloads.join("clip.mp4")).unwrap();
    assert_eq!(sha256_bytes(&disk), video_sha);

    // 另测未落盘区间只读直通：挪走成品并构造半截 work_dir/data（仅 0..65536 已落盘），
    // 验证已落盘区间零上游请求、未落盘区间直通返回准确字节且 ranges.json 丝毫未被修改
    std::fs::remove_file(downloads.join("clip.mp4")).unwrap();
    let work_dir = downloads.join("clip.mp4.hsdl");
    std::fs::create_dir_all(&work_dir).unwrap();
    std::fs::write(
        work_dir.join("job.json"),
        format!(
            r#"{{"kind":"file","length":{},"etag":"\"v1-direct-video\""}}"#,
            video_bytes.len()
        ),
    )
    .unwrap();
    let ranges_json = r#"{"ranges":[[0,65536]]}"#;
    std::fs::write(work_dir.join("ranges.json"), ranges_json).unwrap();
    std::fs::write(work_dir.join("data"), &video_bytes[..65536]).unwrap();

    let hits_mid = hits.load(Ordering::Relaxed);
    rt.block_on(async {
        let local_resp = client
            .get(&target.url)
            .header(header::RANGE, "bytes=0-4095")
            .send()
            .await
            .unwrap();
        assert_eq!(local_resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            local_resp.bytes().await.unwrap().as_ref(),
            &video_bytes[0..4096]
        );
        assert_eq!(
            hits.load(Ordering::Relaxed),
            hits_mid,
            "命中本地已落盘区间不应请求上游"
        );

        let remote_resp = client
            .get(&target.url)
            .header(header::RANGE, "bytes=200000-204095")
            .send()
            .await
            .unwrap();
        assert_eq!(remote_resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            remote_resp.bytes().await.unwrap().as_ref(),
            &video_bytes[200_000..=204_095]
        );
        assert!(
            hits.load(Ordering::Relaxed) > hits_mid,
            "未落盘区间应经只读直通 Range 拉取"
        );
    });
    assert_eq!(
        std::fs::read_to_string(work_dir.join("ranges.json")).unwrap(),
        ranges_json,
        "只读直通补拉绝不得修改 ranges.json 或破坏原落盘状态"
    );

    service.close().unwrap();
}

/// 3. HLS（m3u8）边下边播端到端验证：真实驱动 `hs-m3u8` 下载并门控后续分片，核验动态 Event M3U8、`work_dir` 已解密原子分片逐字节直读、路径穿越拒绝、下载完成合并 MP4 后自动切流到成品 Range 流（且旧动态令牌吊销）以及移除任务后吊销。
#[test]
fn hls_workdir_dynamic_playlist_and_finished_handoff() {
    let dir = test_dir("hls-stream");
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/ts_a");
    let seg0 = std::fs::read(fixtures.join("seg0.ts")).unwrap();
    let seg1 = std::fs::read(fixtures.join("seg1.ts")).unwrap();

    let seg1_arrived = Arc::new(tokio::sync::Notify::new());
    let seg1_release = Arc::new(tokio::sync::Notify::new());
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.0,\nseg0.ts\n#EXTINF:1.0,\nseg1.ts\n#EXT-X-ENDLIST\n";

    let rt = Runtime::new().unwrap();
    let base = rt.block_on({
        let seg0 = seg0.clone();
        let seg1 = seg1.clone();
        let arrived = seg1_arrived.clone();
        let release = seg1_release.clone();
        let released = released.clone();
        async move {
            let app = Router::new().fallback(move |uri: axum::http::Uri| {
                let path = uri.path().trim_start_matches('/').to_owned();
                let seg0 = seg0.clone();
                let seg1 = seg1.clone();
                let arrived = arrived.clone();
                let release = release.clone();
                let released = released.clone();
                async move {
                    match path.as_str() {
                        "index.m3u8" => (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                            playlist.as_bytes().to_vec(),
                        )
                            .into_response(),
                        "seg0.ts" => (StatusCode::OK, [(header::CONTENT_TYPE, "video/mp2t")], seg0)
                            .into_response(),
                        "seg1.ts" => {
                            if !released.load(Ordering::Acquire) {
                                arrived.notify_waiters();
                                release.notified().await;
                            }
                            (StatusCode::OK, [(header::CONTENT_TYPE, "video/mp2t")], seg1)
                                .into_response()
                        }
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            });
            let listener = tokio::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            format!("http://{addr}")
        }
    });

    let (service, mut events) = open_service(&dir.join("tasks.sqlite"));
    let pasted = rt
        .block_on(service.paste(&format!("{base}/index.m3u8"), &downloads, 1000))
        .unwrap();
    let task_id = pasted[0].as_ref().unwrap().id;
    rt.block_on(wait_status(&mut events, task_id, Status::Running));
    // 等待 seg1 请求到达门控且 seg0 已原子落盘
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), seg1_arrived.notified())
            .await
            .expect("等待 seg1 门控超时");
    });

    let live_target = service.stream_url(task_id, None).unwrap();
    assert!(live_target.url.ends_with("/index.m3u8"));
    assert_eq!(live_target.mime, "application/vnd.apple.mpegurl");
    let base_prefix = live_target.url.trim_end_matches("index.m3u8");

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    rt.block_on(async {
        // 1) 下载中应输出动态 EVENT 播放列表，含 seg0（.ts 后缀）且无 ENDLIST
        let m3u8 = client
            .get(&live_target.url)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(m3u8.contains("#EXT-X-PLAYLIST-TYPE:EVENT"), "{m3u8}");
        assert!(m3u8.contains("#EXT-X-MEDIA-SEQUENCE:0"), "{m3u8}");
        assert!(!m3u8.contains("#EXT-X-ENDLIST"), "{m3u8}");
        let seg_uri = m3u8
            .lines()
            .find(|line| !line.starts_with('#') && line.ends_with(".ts"))
            .expect("动态 m3u8 应包含至少一个 .ts 分片 URI");

        // 2) 分片字节与原始 seg0.ts 逐字节一致，且路径穿越返回 404
        let seg_resp = client
            .get(format!("{base_prefix}{seg_uri}"))
            .send()
            .await
            .unwrap();
        assert_eq!(seg_resp.status(), StatusCode::OK);
        assert_eq!(seg_resp.bytes().await.unwrap().as_ref(), seg0.as_slice());

        let bad_seg = format!("{base_prefix}track/0/seg/../../job.json");
        assert_eq!(
            client.get(&bad_seg).send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    });

    // 3) 放行 seg1 等待下载合并完成（Status::Done）
    released.store(true, Ordering::Release);
    seg1_release.notify_waiters();
    rt.block_on(wait_status(&mut events, task_id, Status::Done));

    // 4) 完成后再次取流应自动升级为成品 MP4 Range 流（新令牌），旧动态 m3u8 令牌立即失效
    let done_target = service.stream_url(task_id, None).unwrap();
    assert_eq!(done_target.mime, "video/mp4");
    assert_ne!(done_target.url, live_target.url);
    let task_now = service
        .tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.id == task_id)
        .unwrap();
    let mp4_path = task_now.spec.outputs()[0].to_path_buf();
    let mp4_bytes = std::fs::read(&mp4_path).unwrap();
    assert_eq!(done_target.total_bytes, mp4_bytes.len() as u64);

    rt.block_on(async {
        assert_eq!(
            client.get(&live_target.url).send().await.unwrap().status(),
            StatusCode::NOT_FOUND,
            "切流升级后旧动态 m3u8 令牌应立即失效"
        );
        let range_resp = client
            .get(&done_target.url)
            .header(header::RANGE, "bytes=0-1023")
            .send()
            .await
            .unwrap();
        assert_eq!(range_resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            range_resp.bytes().await.unwrap().as_ref(),
            &mp4_bytes[..1024]
        );
    });

    // 5) 移除任务后成品流令牌立即吊销返回 404
    rt.block_on(service.forget(task_id)).unwrap().unwrap();
    rt.block_on(async {
        assert_eq!(
            client.get(&done_target.url).send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    });
    service.close().unwrap();
}
