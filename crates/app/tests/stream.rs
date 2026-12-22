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
