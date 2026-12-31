//! 下载地址过期识别、HTML 伪装成品拦截、三种换源方式、复用本地进度前的多重身份核对（含全部已下载区间逐字节比对）
//! 与「重新下载 · 另存（不删原任务已下进度）」的端到端集成测试。

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use hs_m3u8_core::{Proxy, Saved, Url};
use solen_app::page::{Cookie, Page, PageEvent, PageHost, PagePace, PageSession};
use solen_app::plugin::{Bundle, Bundled};
use solen_app::{
    Accept, Answer, BrowserKind, BrowserSubmission, ChecksumMode, Event, Events, FailureKind,
    GitHub, InstallFrom, MismatchItem, Offer, OutputKind, PluginConfig, PluginState, ReplaceInput,
    ReplaceOutcome, Service, Stage, Status, Store, TaskId, TorrentNetwork, is_expired_download,
};
use tokio::runtime::Runtime;
use tokio::sync::{Notify, mpsc};

fn scratch_dir(name: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "solen-expire-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct CleanupDir(PathBuf);

impl std::ops::Deref for CleanupDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for CleanupDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn runtime_bundle() -> Bundle {
    static BUNDLE: std::sync::OnceLock<Bundle> = std::sync::OnceLock::new();
    BUNDLE
        .get_or_init(|| {
            let dist = workspace_root().join("third_party/runtime/dist");
            let env = std::fs::read_to_string(dist.join("bundle.env"))
                .expect("缺少 third_party/runtime/dist/bundle.env，请先运行 make runtime");
            let get = |key: &str| {
                env.lines()
                    .find_map(|line| line.strip_prefix(&format!("{key}=")))
                    .unwrap_or_else(|| panic!("bundle.env 缺少 {key}"))
                    .to_owned()
            };
            let quickjs = get("QUICKJS_FILE");
            Bundle {
                python: Bundled {
                    id: get("PYTHON_ID"),
                    bytes: std::fs::read(dist.join("python.tar.zst")).unwrap().into(),
                    executable: get("PYTHON_EXECUTABLE"),
                },
                quickjs: Bundled {
                    id: get("QUICKJS_ID"),
                    bytes: std::fs::read(dist.join(&quickjs)).unwrap().into(),
                    executable: quickjs,
                },
            }
        })
        .clone()
}

fn new_service(dir: &Path) -> (Service, Events) {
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
    service.set_checksum(ChecksumMode::Sha256).unwrap();
    (service, events)
}

fn new_service_with_example_plugin(rt: &Runtime, dir: &Path) -> (Service, Events) {
    let (service, mut events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: dir.join("plugins"),
            bundle: Some(runtime_bundle()),
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse("http://127.0.0.1:9/index.json").unwrap(),
            repo_index_base: None,
            official_mirror: None,
            index_timeouts: PluginConfig::DEFAULT_INDEX_TIMEOUTS,
            package_timeouts: None,
            github: GitHub {
                api: Url::parse("http://127.0.0.1:9/").unwrap(),
                archive: Url::parse("http://127.0.0.1:9/").unwrap(),
            },
            legacy: None,
            update_every: None,
            host_compat: solen_plugin::HostCompat::current(),
        },
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();
    let example_path = workspace_root().join("plugins/example");
    let inspection = rt
        .block_on(service.inspect_plugin(InstallFrom::Local(example_path.clone())))
        .unwrap()
        .unwrap();
    service
        .install_plugin(
            "example",
            InstallFrom::Local(example_path),
            Accept {
                permissions: inspection.permissions,
                sites: BTreeMap::new(),
            },
        )
        .unwrap();
    rt.block_on(async {
        loop {
            if let Some(info) = service.plugins().into_iter().find(|p| p.id == "example") {
                match info.state {
                    PluginState::Ready => break,
                    PluginState::Installing(_) | PluginState::Updating(_) => {}
                    other => panic!("example 插件安装异常：{other:?}"),
                }
            }
            events.recv().await.expect("事件流意外关闭");
        }
    });
    (service, events)
}

fn deterministic_bytes(len: usize, seed: u32) -> Vec<u8> {
    (0..len as u32)
        .map(|i| ((i.wrapping_add(seed)).wrapping_mul(2_654_435_761) >> 15) as u8)
        .collect()
}

/// 标准 HTTP Range 响应构造器（无 ETag / Last-Modified，用于强制检验已下载区间比对）。
fn serve_bytes_with_range(
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    content_type: &str,
    accept_ranges: bool,
) -> Response {
    let total = body.len();
    if *method == Method::HEAD {
        let mut resp = (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, content_type.to_owned()),
                (header::CONTENT_LENGTH, total.to_string()),
            ],
            Vec::<u8>::new(),
        )
            .into_response();
        if accept_ranges {
            resp.headers_mut()
                .insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
        }
        return resp;
    }

    if accept_ranges
        && let Some(raw_range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
        && let Some(spec) = raw_range.strip_prefix("bytes=")
        && let Some((start_s, end_s)) = spec.split_once('-')
        && let Ok(start) = start_s.trim().parse::<usize>()
    {
        if start >= total {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{total}"))],
                Vec::<u8>::new(),
            )
                .into_response();
        }
        let end_inclusive = if end_s.trim().is_empty() {
            total - 1
        } else {
            end_s
                .trim()
                .parse::<usize>()
                .unwrap_or(total - 1)
                .min(total - 1)
        };
        if end_inclusive >= start {
            let slice = body[start..=end_inclusive].to_vec();
            return (
                StatusCode::PARTIAL_CONTENT,
                [
                    (header::CONTENT_TYPE, content_type.to_owned()),
                    (header::ACCEPT_RANGES, "bytes".to_owned()),
                    (
                        header::CONTENT_RANGE,
                        format!("bytes {start}-{end_inclusive}/{total}"),
                    ),
                    (header::CONTENT_LENGTH, slice.len().to_string()),
                ],
                slice,
            )
                .into_response();
        }
    }

    let mut resp = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type.to_owned()),
            (header::CONTENT_LENGTH, total.to_string()),
        ],
        body.to_vec(),
    )
        .into_response();
    if accept_ranges {
        resp.headers_mut()
            .insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
    }
    resp
}

async fn wait_ended_at(events: &mut Events, id: TaskId, label: &str) -> Status {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(Event::Ended {
                id: eid, status, ..
            }) = events.recv().await
                && eid == id
            {
                return status;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("等待任务结束事件超时（{label}）"))
}

async fn wait_ended(events: &mut Events, id: TaskId) -> Status {
    wait_ended_at(events, id, "default").await
}

#[derive(Clone)]
enum OldLinkMode {
    /// 允许下载前 `cutoff` 字节（短响应 `206 bytes 0-(cutoff-1)/total`），请求 `start >= cutoff` 时返回 `code` 模拟中途签名过期
    ExpireAfterBytes(usize, StatusCode),
    /// 返回 200 OK 的 HTML 登录页
    HtmlLoginPage,
    /// 返回 200 OK 且伪装成 `application/octet-stream`（带 Range）的 HTML 错误页
    DisguisedOctetStreamHtml,
    /// 返回指定 HTTP 错误状态码（如 403 / 410）
    HttpStatus(StatusCode),
}

/// 模拟支持 Range 的服务器在传输完前 `cutoff` 字节后签名过期返回 `expired_code`。
fn serve_expiring_at_offset(
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    content_type: &str,
    cutoff: usize,
    expired_code: StatusCode,
) -> Response {
    let total = body.len();
    if *method == Method::HEAD {
        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, content_type.to_owned()),
                (header::ACCEPT_RANGES, "bytes".to_owned()),
                (header::CONTENT_LENGTH, total.to_string()),
            ],
            Vec::<u8>::new(),
        )
            .into_response();
    }
    if let Some(raw_range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
        && let Some(spec) = raw_range.strip_prefix("bytes=")
        && let Some((start_s, end_s)) = spec.split_once('-')
        && let Ok(start) = start_s.trim().parse::<usize>()
    {
        if start >= cutoff {
            return (expired_code, "Signed URL expired mid-transfer").into_response();
        }
        let max_end = cutoff.min(total) - 1;
        let requested_end = if end_s.trim().is_empty() {
            max_end
        } else {
            end_s
                .trim()
                .parse::<usize>()
                .unwrap_or(max_end)
                .min(max_end)
        };
        let slice = body[start..=requested_end].to_vec();
        return (
            StatusCode::PARTIAL_CONTENT,
            [
                (header::CONTENT_TYPE, content_type.to_owned()),
                (header::ACCEPT_RANGES, "bytes".to_owned()),
                (
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{requested_end}/{total}"),
                ),
                (header::CONTENT_LENGTH, slice.len().to_string()),
            ],
            slice,
        )
            .into_response();
    }
    serve_bytes_with_range(method, headers, body, content_type, true)
}

#[derive(Clone)]
struct FileMatrixState {
    old_mode: Arc<Mutex<OldLinkMode>>,
    payload_a: Arc<Vec<u8>>,
    payload_tampered_prefix: Arc<Vec<u8>>,
    payload_diff_size: Arc<Vec<u8>>,
    prefix_range_probes: Arc<AtomicUsize>,
}

async fn handle_file_matrix(
    State(st): State<FileMatrixState>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    match uri.path() {
        "/v1/release.bin" => {
            let mode = st.old_mode.lock().unwrap().clone();
            match mode {
                OldLinkMode::ExpireAfterBytes(cutoff, code) => serve_expiring_at_offset(
                    &method,
                    &headers,
                    &st.payload_a,
                    "application/octet-stream",
                    cutoff,
                    code,
                ),
                OldLinkMode::HtmlLoginPage => (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    "<!DOCTYPE html><html><head><title>Sign in</title></head><body>Session expired, please sign in.</body></html>",
                )
                    .into_response(),
                OldLinkMode::DisguisedOctetStreamHtml => {
                    let html = b"<!DOCTYPE html><html><body>Expired CDN signature</body></html>";
                    serve_bytes_with_range(
                        &method,
                        &headers,
                        html,
                        "application/octet-stream",
                        true,
                    )
                }
                OldLinkMode::HttpStatus(code) => (code, "Link expired").into_response(),
            }
        }
        "/v2/login-wall" => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            "<html><body>Login required</body></html>",
        )
            .into_response(),
        "/v2/no-range.bin" => serve_bytes_with_range(
            &method,
            &headers,
            &st.payload_a,
            "application/octet-stream",
            false,
        ),
        "/v2/tampered-prefix.bin" => serve_bytes_with_range(
            &method,
            &headers,
            &st.payload_tampered_prefix,
            "application/octet-stream",
            true,
        ),
        "/v2/newer-size.bin" => serve_bytes_with_range(
            &method,
            &headers,
            &st.payload_diff_size,
            "application/octet-stream",
            true,
        ),
        "/v2/fresh-signed.bin" => {
            // 校验必须携带来自新 cURL 的 Cookie 头
            let authed = headers
                .get(header::COOKIE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|c| c.contains("cdn_token=fresh_ok"));
            if !authed {
                return StatusCode::FORBIDDEN.into_response();
            }
            if headers
                .get(header::RANGE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|r| matches!(r, "bytes=0-65535" | "bytes=65536-98303"))
            {
                st.prefix_range_probes.fetch_add(1, Ordering::Relaxed);
            }
            serve_bytes_with_range(
                &method,
                &headers,
                &st.payload_a,
                "application/octet-stream",
                true,
            )
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// 全面检验直链文件：
/// 1. 续传遇 `200 OK` HTML 登录页、伪装 `application/octet-stream` HTML 错误页、`410 Gone` 均绝不写入成品或标完成，
///    任务进入 `is_expired_download == true` 且本地已下 96 KiB 分毫保留；
/// 2. 换源核对拦截 HTML 网页、无 Range、同大小异首段（96 KiB Range 比对 `PrefixMismatch`）、异大小（`SizeChanged`）；
/// 3. 「重新下载 · 另存」（`redownload_unconfirmed`）自动编号另存为 `release 2.bin` 下完，且原任务已下 96 KiB 数据丝毫无损；
/// 4. 提交跨源多行 cURL 新签名地址，服务端确实收到 `Range: bytes=0-98303` 首段比对请求，核对一致后断点续传完成，
///    最终 `release.bin` 200 KiB 与原始数据逐字节相等。
#[test]
fn direct_file_expiration_rejects_html_verifies_range_prefix_and_redownloads_save_as() {
    let dir = CleanupDir(scratch_dir("direct-file"));
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let payload_a = deterministic_bytes(200 * 1024, 7);
    let mut payload_tampered = payload_a.clone();
    payload_tampered[96 * 1024 - 1] ^= 0xFF;
    let payload_diff_size = deterministic_bytes(240 * 1024, 7);

    let rt = Runtime::new().unwrap();
    let (service, mut events) = new_service(&dir);

    let state = FileMatrixState {
        old_mode: Arc::new(Mutex::new(OldLinkMode::ExpireAfterBytes(
            96 * 1024,
            StatusCode::GONE,
        ))),
        payload_a: Arc::new(payload_a.clone()),
        payload_tampered_prefix: Arc::new(payload_tampered),
        payload_diff_size: Arc::new(payload_diff_size.clone()),
        prefix_range_probes: Arc::new(AtomicUsize::new(0)),
    };

    let base = rt.block_on(async {
        let app = axum::Router::new()
            .fallback(handle_file_matrix)
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    // 下载完前 96 KiB 后请求 96 KiB..200 KiB 时遇到 410 Gone：自动落盘保留前 96 KiB 并进入过期恢复态
    let id = rt.block_on(async {
        let mut pasted = service
            .paste(&format!("{base}/v1/release.bin"), &downloads, 10)
            .await
            .unwrap();
        let id = pasted.remove(0).unwrap().id;
        let ended = wait_ended(&mut events, id).await;
        assert!(
            matches!(ended, Status::Failed(ref f) if f.kind == FailureKind::Status(410)),
            "{ended:?}"
        );
        id
    });
    assert!(is_expired_download(&service.task(id).unwrap()));

    let saved_before = match rt.block_on(service.inspect(id)).unwrap().unwrap() {
        Some(Saved::File(saved)) => saved.bytes,
        other => panic!("预期读到文件部分进度，实际：{other:?}"),
    };
    assert_eq!(saved_before, 96 * 1024);

    // 1a. 旧地址返回 200 OK text/html 登录页：严禁当完成写出，必须停在过期恢复态且保留已下字节
    *state.old_mode.lock().unwrap() = OldLinkMode::HtmlLoginPage;
    service.resume(id).unwrap();
    let st_html = rt.block_on(wait_ended(&mut events, id));
    assert!(matches!(st_html, Status::Failed(_)), "{st_html:?}");
    assert!(!downloads.join("release.bin").exists());
    let task_after_html = service.task(id).unwrap();
    assert!(is_expired_download(&task_after_html));
    let saved_after_html = match rt.block_on(service.inspect(id)).unwrap().unwrap() {
        Some(Saved::File(s)) => s.bytes,
        other => panic!("已下进度丢失：{other:?}"),
    };
    assert_eq!(saved_after_html, saved_before);

    // 1b. 旧地址返回伪装成 application/octet-stream 的 HTML 错误页：同样被首部嗅探拦截
    *state.old_mode.lock().unwrap() = OldLinkMode::DisguisedOctetStreamHtml;
    service.resume(id).unwrap();
    let st_octet_html = rt.block_on(wait_ended(&mut events, id));
    assert!(matches!(st_octet_html, Status::Failed(_)));
    assert!(!downloads.join("release.bin").exists());
    assert!(is_expired_download(&service.task(id).unwrap()));
    let saved_after_octet = match rt.block_on(service.inspect(id)).unwrap().unwrap() {
        Some(Saved::File(s)) => s.bytes,
        other => panic!("{other:?}"),
    };
    assert_eq!(saved_after_octet, saved_before);

    // 1c. 旧地址返回 410 Gone：进入过期恢复态
    *state.old_mode.lock().unwrap() = OldLinkMode::HttpStatus(StatusCode::GONE);
    service.resume(id).unwrap();
    let st_410 = rt.block_on(wait_ended(&mut events, id));
    assert!(matches!(
        st_410,
        Status::Failed(ref f) if f.kind == FailureKind::Status(410)
    ));
    assert!(is_expired_download(&service.task(id).unwrap()));

    // 2a. 换源为返回网页的新地址 → Unconfirmed(HtmlPage)
    let out_html = rt
        .block_on(service.replace_source(id, ReplaceInput::Pasted(format!("{base}/v2/login-wall"))))
        .unwrap()
        .unwrap();
    match out_html {
        ReplaceOutcome::Unconfirmed(u) => {
            assert!(
                u.reasons.contains(&MismatchItem::HtmlPage {
                    for_playlist: false
                }),
                "{u:?}"
            );
        }
        other => panic!("应当拒绝网页：{other:?}"),
    }

    // 2b. 换源为不支持 Range 的新地址 → Unconfirmed(NoRanges)
    let out_norange = rt
        .block_on(
            service.replace_source(id, ReplaceInput::Pasted(format!("{base}/v2/no-range.bin"))),
        )
        .unwrap()
        .unwrap();
    match out_norange {
        ReplaceOutcome::Unconfirmed(u) => {
            assert!(u.reasons.contains(&MismatchItem::NoRanges), "{u:?}");
        }
        other => panic!("应当拒绝无 Range：{other:?}"),
    }

    // 2c. 换源为同大小（200 KiB）、无 ETag、支持 Range、但前 64 KiB 相同、第 96 KiB 有 1 字节不同的新地址 → Unconfirmed(PrefixMismatch)
    let out_tampered = rt
        .block_on(service.replace_source(
            id,
            ReplaceInput::Pasted(format!("{base}/v2/tampered-prefix.bin")),
        ))
        .unwrap()
        .unwrap();
    match out_tampered {
        ReplaceOutcome::Unconfirmed(u) => {
            assert_eq!(u.reasons, vec![MismatchItem::PrefixMismatch]);
            assert_eq!(u.downloaded_bytes, saved_before);
        }
        other => panic!("首段字节不同必须拦截：{other:?}"),
    }

    // 2d. 换源为异大小（240 KiB）的新地址 → Unconfirmed(SizeChanged)，建议另存为 release 2.bin
    let out_size = rt
        .block_on(service.replace_source(
            id,
            ReplaceInput::Pasted(format!("{base}/v2/newer-size.bin")),
        ))
        .unwrap()
        .unwrap();
    match out_size {
        ReplaceOutcome::Unconfirmed(u) => {
            assert_eq!(
                u.reasons,
                vec![MismatchItem::SizeChanged {
                    expected: payload_a.len() as u64,
                    actual: Some(payload_diff_size.len() as u64),
                }]
            );
            assert_eq!(u.suggested_save_as, "release 2.bin");
        }
        other => panic!("大小不同必须拦截：{other:?}"),
    }
    assert!(service.unconfirmed_source(id).is_some());

    // 3. 选择「重新下载 · 另存」：新建自动编号任务下载 release 2.bin，原任务与已下 96 KiB 数据保持原样！
    let redownloaded = rt
        .block_on(service.redownload_unconfirmed(id, 20))
        .unwrap()
        .unwrap();
    assert_ne!(redownloaded.id, id);
    assert!(service.unconfirmed_source(id).is_none());
    assert_eq!(
        rt.block_on(wait_ended(&mut events, redownloaded.id)),
        Status::Done
    );
    assert_eq!(
        std::fs::read(downloads.join("release 2.bin")).unwrap(),
        payload_diff_size
    );
    // 核对原任务未受任何破坏
    assert!(is_expired_download(&service.task(id).unwrap()));
    let saved_still_intact = match rt.block_on(service.inspect(id)).unwrap().unwrap() {
        Some(Saved::File(s)) => s.bytes,
        other => panic!("原任务已下数据被破坏：{other:?}"),
    };
    assert_eq!(saved_still_intact, saved_before);
    assert!(!downloads.join("release.bin").exists());

    // 4. 提交多行 cURL 新签名地址：通过 96 KiB Range 校验，无缝续传剩余字节直至完成
    let curl_cmd = format!(
        "curl '{base}/v2/fresh-signed.bin?sig=renewed' \\\n  -H 'Cookie: cdn_token=fresh_ok'"
    );
    let out_resumed = rt
        .block_on(service.replace_source(id, ReplaceInput::Pasted(curl_cmd)))
        .unwrap()
        .unwrap();
    assert!(matches!(out_resumed, ReplaceOutcome::Resumed(_)));
    assert_eq!(
        state.prefix_range_probes.load(Ordering::Relaxed),
        2,
        "应当向新签名直链发起覆盖已下载 96 KiB 的 2 次 64 KiB 窗口校验且启动时不重复校验"
    );
    assert_eq!(rt.block_on(wait_ended(&mut events, id)), Status::Done);
    assert_eq!(
        std::fs::read(downloads.join("release.bin")).unwrap(),
        payload_a
    );

    service.close().unwrap();
}

/// 既有 `406 Not Acceptable` 回退浏览器导航请求头的契约保持完好。
#[test]
fn http_406_retries_with_navigation_headers_and_completes() {
    let dir = CleanupDir(scratch_dir("http-406"));
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let payload = deterministic_bytes(32 * 1024, 42);

    let rt = Runtime::new().unwrap();
    let (service, mut events) = new_service(&dir);

    let payload_srv = payload.clone();
    let base = rt.block_on(async {
        let app = axum::Router::new().route(
            "/strict.bin",
            axum::routing::any(move |method: Method, headers: HeaderMap| {
                let body = payload_srv.clone();
                async move {
                    let has_nav_accept = headers
                        .get(header::ACCEPT)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|a| a.contains("text/html"));
                    if !has_nav_accept {
                        return StatusCode::NOT_ACCEPTABLE.into_response();
                    }
                    serve_bytes_with_range(
                        &method,
                        &headers,
                        &body,
                        "application/octet-stream",
                        true,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    let id = rt.block_on(async {
        let mut pasted = service
            .paste(&format!("{base}/strict.bin"), &downloads, 1)
            .await
            .unwrap();
        pasted.remove(0).unwrap().id
    });
    assert_eq!(rt.block_on(wait_ended(&mut events, id)), Status::Done);
    assert_eq!(
        std::fs::read(downloads.join("strict.bin")).unwrap(),
        payload
    );
    service.close().unwrap();
}

/// 流媒体（`Kind::Hls`）换源多重身份核对：
/// - 锁定选轨身份（`VariantKey`）、点播/直播形态与分片计划；
/// - 直播顶替点播报 `LiveMismatch`，缺少原选清晰度报 `TrackMissing`，分片数不同报 `PlanMismatch`；
/// - 清单结构相同但已下载第 0 片内容不同的篡改源，触发核心续传复核失败自动回滚为 `Unconfirmed(PrefixMismatch)`，不毁已下分片；
/// - 同一流的新签名清单核对通过，续传剩余分片合并写出 MP4。
#[test]
fn hls_vod_replace_verifies_track_identity_live_mode_and_rolls_back_on_segment_mismatch() {
    let dir = CleanupDir(scratch_dir("hls-replace"));
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let fixtures = workspace_root().join("tests/fixtures/media/ts_a");
    let seg0 = std::fs::read(fixtures.join("seg0.ts")).unwrap();
    let seg1 = std::fs::read(fixtures.join("seg1.ts")).unwrap();
    let mut seg0_tampered = seg0.clone();
    let mid = seg0_tampered.len() / 2;
    seg0_tampered[mid] ^= 0xFF;

    let rt = Runtime::new().unwrap();
    let (service, mut events) = new_service(&dir);

    let seg1_gate = Arc::new(Notify::new());
    let old_expired = Arc::new(Mutex::new(false));

    let master_ok = "#EXTM3U\n\
        #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720\nhigh.m3u8\n";
    let media_ok = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.0,\nseg0.ts\n#EXTINF:1.0,\nseg1.ts\n#EXT-X-ENDLIST\n";
    let master_only_low = "#EXTM3U\n\
        #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n";
    let media_live =
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.0,\nseg0.ts\n#EXTINF:1.0,\nseg1.ts\n";
    let master_three_segs = "#EXTM3U\n\
        #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720\nthree.m3u8\n";
    let media_three_segs = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.0,\nseg0.ts\n#EXTINF:1.0,\nseg1.ts\n#EXTINF:1.0,\nseg0.ts\n#EXT-X-ENDLIST\n";
    let master_tampered = "#EXTM3U\n\
        #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720\nhigh.m3u8\n";
    let media_tampered = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.0,\nseg0.ts\n#EXTINF:1.0,\nseg1.ts\n#EXT-X-ENDLIST\n";

    let bodies: Arc<HashMap<String, (&'static str, Vec<u8>)>> = Arc::new(HashMap::from([
        (
            "old/master.m3u8".into(),
            (
                "application/vnd.apple.mpegurl",
                master_ok.as_bytes().to_vec(),
            ),
        ),
        (
            "old/high.m3u8".into(),
            (
                "application/vnd.apple.mpegurl",
                media_ok.as_bytes().to_vec(),
            ),
        ),
        (
            "old/low.m3u8".into(),
            (
                "application/vnd.apple.mpegurl",
                media_ok.as_bytes().to_vec(),
            ),
        ),
        ("old/seg0.ts".into(), ("video/mp2t", seg0.clone())),
        ("old/seg1.ts".into(), ("video/mp2t", seg1.clone())),
        (
            "fresh/master.m3u8".into(),
            (
                "application/vnd.apple.mpegurl",
                master_ok.as_bytes().to_vec(),
            ),
        ),
        (
            "fresh/high.m3u8".into(),
            (
                "application/vnd.apple.mpegurl",
                media_ok.as_bytes().to_vec(),
            ),
        ),
        (
            "fresh/low.m3u8".into(),
            (
                "application/vnd.apple.mpegurl",
                media_ok.as_bytes().to_vec(),
            ),
        ),
        ("fresh/seg0.ts".into(), ("video/mp2t", seg0)),
        ("fresh/seg1.ts".into(), ("video/mp2t", seg1)),
        (
            "bad/only_low.m3u8".into(),
            (
                "application/vnd.apple.mpegurl",
                master_only_low.as_bytes().to_vec(),
            ),
        ),
        (
            "bad/low.m3u8".into(),
            (
                "application/vnd.apple.mpegurl",
                media_ok.as_bytes().to_vec(),
            ),
        ),
        (
            "bad/live.m3u8".into(),
            (
                "application/vnd.apple.mpegurl",
                media_live.as_bytes().to_vec(),
            ),
        ),
        (
            "bad/master_three.m3u8".into(),
            (
                "application/vnd.apple.mpegurl",
                master_three_segs.as_bytes().to_vec(),
            ),
        ),
        (
            "bad/three.m3u8".into(),
            (
                "application/vnd.apple.mpegurl",
                media_three_segs.as_bytes().to_vec(),
            ),
        ),
        (
            "tampered/master.m3u8".into(),
            (
                "application/vnd.apple.mpegurl",
                master_tampered.as_bytes().to_vec(),
            ),
        ),
        (
            "tampered/high.m3u8".into(),
            (
                "application/vnd.apple.mpegurl",
                media_tampered.as_bytes().to_vec(),
            ),
        ),
        (
            "tampered/low.m3u8".into(),
            (
                "application/vnd.apple.mpegurl",
                media_ok.as_bytes().to_vec(),
            ),
        ),
        ("tampered/seg0.ts".into(), ("video/mp2t", seg0_tampered)),
        ("tampered/seg1.ts".into(), ("video/mp2t", vec![0u8; 188])),
    ]));

    let gate_srv = seg1_gate.clone();
    let expired_srv = old_expired.clone();
    let bodies_srv = bodies.clone();
    let base = rt.block_on(async {
        let app = axum::Router::new().fallback(move |uri: Uri| {
            let path = uri.path().trim_start_matches('/').to_owned();
            let gate = gate_srv.clone();
            let expired = expired_srv.clone();
            let map = bodies_srv.clone();
            async move {
                if path.starts_with("old/") && *expired.lock().unwrap() {
                    return StatusCode::FORBIDDEN.into_response();
                }
                if path == "old/seg1.ts" {
                    gate.notified().await;
                }
                match map.get(&path) {
                    Some((ct, data)) => {
                        ([(header::CONTENT_TYPE, *ct)], data.clone()).into_response()
                    }
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    let id = rt.block_on(async {
        let mut pasted = service
            .paste(&format!("{base}/old/master.m3u8"), &downloads, 1)
            .await
            .unwrap();
        let id = pasted.remove(0).unwrap().id;

        // 多档清晰度停在选画质：按界面真实做法用 `VariantInfo::choice()` 锁定 1280x720 选轨身份（VariantKey）
        let quality_probe = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(Event::Stage {
                    id: sid,
                    stage: Some(stage),
                }) = events.recv().await
                    && sid == id
                    && let Stage::Asking(Offer::Quality(probe)) = *stage
                {
                    return probe;
                }
            }
        })
        .await
        .expect("等待 HLS 选画质超时");
        let high_choice = quality_probe
            .master
            .as_ref()
            .unwrap()
            .variants
            .iter()
            .find(|v| {
                v.resolution
                    .is_some_and(|r| r.width == 1280 && r.height == 720)
            })
            .expect("应当存在 1280x720 档位")
            .choice();
        let pref = hs_m3u8_core::hls::Preference {
            variant: high_choice,
            ..Default::default()
        };
        service
            .choose(
                id,
                Answer::Hls {
                    preference: pref,
                    output: OutputKind::Mp4,
                    subtitles: solen_app::SubtitleDelivery::default(),
                    folder: downloads.clone(),
                    audio_only: false,
                    clip: None,
                    live_options: Default::default(),
                },
            )
            .unwrap();

        // 等第 1 片（seg0.ts）下载完后暂停，使旧清单过期变 403
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(Event::Progress {
                    id: pid, progress, ..
                }) = events.recv().await
                    && pid == id
                    && progress.segments.done >= 1
                {
                    break;
                }
            }
        })
        .await
        .expect("等待 seg0 下载完成超时");

        service.pause(id);
        seg1_gate.notify_waiters();
        assert_eq!(wait_ended(&mut events, id).await, Status::Paused);

        *old_expired.lock().unwrap() = true;
        service.resume(id).unwrap();
        let ended = wait_ended(&mut events, id).await;
        assert!(matches!(
            ended,
            Status::Failed(ref f) if f.kind == FailureKind::Status(403)
        ));
        id
    });
    assert!(is_expired_download(&service.task(id).unwrap()));

    // 1. 直播清单顶替点播 → LiveMismatch
    let out_live = rt
        .block_on(service.replace_source(id, ReplaceInput::Pasted(format!("{base}/bad/live.m3u8"))))
        .unwrap()
        .unwrap();
    assert!(matches!(
        out_live,
        ReplaceOutcome::Unconfirmed(ref u)
            if u.reasons.contains(&MismatchItem::LiveMismatch {
                expected_live: false,
                actual_live: true,
            })
    ));

    // 2. 缺少原锁定 720p 轨道的清单 → TrackMissing
    let out_missing = rt
        .block_on(service.replace_source(
            id,
            ReplaceInput::Pasted(format!("{base}/bad/only_low.m3u8")),
        ))
        .unwrap()
        .unwrap();
    assert!(matches!(
        out_missing,
        ReplaceOutcome::Unconfirmed(ref u) if u.reasons.contains(&MismatchItem::TrackMissing)
    ));

    // 3. 分片总数不一致的清单 → PlanMismatch
    let out_plan = rt
        .block_on(service.replace_source(
            id,
            ReplaceInput::Pasted(format!("{base}/bad/master_three.m3u8")),
        ))
        .unwrap()
        .unwrap();
    assert!(matches!(
        out_plan,
        ReplaceOutcome::Unconfirmed(ref u) if u.reasons.contains(&MismatchItem::PlanMismatch)
    ));

    // 4. 轨道与分片计划一致，但第 0 片内容被篡改 → 写库前同步预核验发现分片字节不符，无副作用直接返回 Unconfirmed(PrefixMismatch)
    while events.try_recv().is_ok() {}
    let out_tampered = rt
        .block_on(service.replace_source(
            id,
            ReplaceInput::Pasted(format!("{base}/tampered/master.m3u8")),
        ))
        .unwrap()
        .unwrap();
    match out_tampered {
        ReplaceOutcome::Unconfirmed(u) => {
            assert_eq!(u.reasons, vec![MismatchItem::PrefixMismatch]);
        }
        other => panic!("分片字节被篡改必须在写库前直接拦截：{other:?}"),
    }
    assert_eq!(
        service.task(id).unwrap().spec.url.as_str(),
        format!("{base}/old/master.m3u8")
    );
    while let Ok(ev) = events.try_recv() {
        assert!(
            !matches!(ev, Event::SourceReplaced { id: eid } if eid == id),
            "核验未通过时严禁提前发出 SourceReplaced"
        );
    }

    // 5. 换上同一视频的新签名清单 → 核对一致，从已有的 seg0 续传 seg1 并合并出 MP4
    let out_fresh = rt
        .block_on(service.replace_source(
            id,
            ReplaceInput::Pasted(format!("{base}/fresh/master.m3u8")),
        ))
        .unwrap()
        .unwrap();
    assert!(matches!(out_fresh, ReplaceOutcome::Resumed(_)));
    assert_eq!(rt.block_on(wait_ended(&mut events, id)), Status::Done);
    let task = service.task(id).unwrap();
    let bytes = std::fs::metadata(task.spec.outputs()[0]).unwrap().len();
    assert!(bytes > 0);
    assert_eq!(task.result.unwrap().bytes, bytes);

    service.close().unwrap();
}

/// 预检和首个分段都正常，后续区间却换成另一版视频。另一个地址在预检后返回等长的登录页。
#[test]
fn web_lane_requires_consistent_validators_and_media_after_identification() {
    let dir = CleanupDir(scratch_dir("web-identity"));
    let rt = Runtime::new().unwrap();
    let (service, mut events) = new_service_with_example_plugin(&rt, &dir);
    let base = rt.block_on(async {
        let page_requests = Arc::new(AtomicUsize::new(0));
        let app =
            axum::Router::new().fallback(move |method: Method, headers: HeaderMap, uri: Uri| {
                let page_requests = page_requests.clone();
                async move {
                    if uri.path() == "/login.mp4" {
                        const PAGE: &[u8] = b"<html>Session expired</html>";
                        if page_requests.fetch_add(1, Ordering::Relaxed) == 0 {
                            return serve_bytes_with_range(
                                &method,
                                &headers,
                                &[1; PAGE.len()],
                                "video/mp4",
                                true,
                            );
                        }
                        return serve_bytes_with_range(&method, &headers, PAGE, "text/html", true);
                    }
                    let start = headers
                        .get(header::RANGE)
                        .is_none_or(|h| h.to_str().unwrap().starts_with("bytes=0-"));
                    let body = [if start { 1 } else { 2 }; 8192];
                    let mut response = if start {
                        serve_expiring_at_offset(
                            &method,
                            &headers,
                            &body,
                            "video/mp4",
                            4096,
                            StatusCode::GONE,
                        )
                    } else {
                        serve_bytes_with_range(&method, &headers, &body, "video/mp4", true)
                    };
                    let tag = if start { r#""a""# } else { r#""b""# };
                    response
                        .headers_mut()
                        .insert(header::ETAG, tag.parse().unwrap());
                    response
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });
    for (name, kind) in [
        ("mix", FailureKind::SourceChanged),
        ("login", FailureKind::WebDenied),
    ] {
        let url = format!("https://example.test/v/{name}?src={base}/{name}.mp4&title={name}");
        let mut tasks = rt.block_on(service.paste(&url, &dir, 1)).unwrap();
        let id = tasks.remove(0).unwrap().id;
        let status = rt.block_on(wait_ended(&mut events, id));
        assert!(
            matches!(&status,Status::Failed(f) if f.kind == kind),
            "{status:?}"
        );
        assert!(!dir.join(format!("{name}.mp4")).exists());
    }
    service.close().unwrap();
}

/// 插件网页视频（`Kind::Web`）换源测试：
/// 下载部分字节后旧分轨地址变 `410`，粘贴另一视频编号报 `VideoIdentityChanged`，
/// 粘贴同视频但分轨首段异内容报 `PrefixMismatch`，粘贴同视频新签名地址通过已下载的 80 KiB 比对并断点续传完成。
#[test]
fn web_plugin_replace_verifies_identity_and_partial_lane_prefix() {
    let dir = CleanupDir(scratch_dir("web-and-page"));
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let media_bytes = deterministic_bytes(160 * 1024, 99);
    let mut media_tampered = media_bytes.clone();
    media_tampered[80 * 1024 - 1] ^= 0xAA;

    let rt = Runtime::new().unwrap();
    let (service, mut events) = new_service_with_example_plugin(&rt, &dir);

    let old_web_mode = Arc::new(Mutex::new(OldLinkMode::ExpireAfterBytes(
        80 * 1024,
        StatusCode::GONE,
    )));

    let mode_srv = old_web_mode.clone();
    let ok_srv = Arc::new(media_bytes.clone());
    let bad_srv = Arc::new(media_tampered);

    let base = rt.block_on(async {
        let app =
            axum::Router::new().fallback(move |method: Method, headers: HeaderMap, uri: Uri| {
                let mode = mode_srv.lock().unwrap().clone();
                let ok_data = ok_srv.clone();
                let bad_data = bad_srv.clone();
                async move {
                    match uri.path() {
                        "/old-lane.mp4" => match mode {
                            OldLinkMode::ExpireAfterBytes(cutoff, code) => {
                                serve_expiring_at_offset(
                                    &method,
                                    &headers,
                                    &ok_data,
                                    "video/mp4",
                                    cutoff,
                                    code,
                                )
                            }
                            OldLinkMode::HttpStatus(code) => code.into_response(),
                            _ => StatusCode::FORBIDDEN.into_response(),
                        },
                        "/tampered-lane.mp4" => {
                            serve_bytes_with_range(&method, &headers, &bad_data, "video/mp4", true)
                        }
                        "/fresh-lane.mp4" => {
                            serve_bytes_with_range(&method, &headers, &ok_data, "video/mp4", true)
                        }
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    // --- Part A: Kind::Web 插件媒体换源（下完前 80 KiB 后遇到 403 过期） ---
    let web_url = format!("https://example.test/v/ep1?src={base}/old-lane.mp4&title=EpisodeOne");
    let web_id = rt.block_on(async {
        let mut pasted = service.paste(&web_url, &downloads, 1).await.unwrap();
        let id = pasted.remove(0).unwrap().id;
        let st = wait_ended_at(&mut events, id, "partA-initial-expire").await;
        assert!(matches!(st, Status::Failed(_)), "{st:?}");
        id
    });
    assert_eq!(
        rt.block_on(service.inspect_web(web_id)).unwrap().unwrap(),
        80 * 1024
    );
    assert!(is_expired_download(&service.task(web_id).unwrap()));
    assert_eq!(
        service.replaceable_plugin(web_id).unwrap().unwrap().0,
        "example"
    );

    // 换成了另一集 ep2 → VideoIdentityChanged
    let wrong_ep = format!("https://example.test/v/ep2?src={base}/fresh-lane.mp4&title=EpisodeTwo");
    let out_wrong_ep = rt
        .block_on(service.replace_source(web_id, ReplaceInput::Pasted(wrong_ep)))
        .unwrap()
        .unwrap();
    assert!(matches!(
        out_wrong_ep,
        ReplaceOutcome::Unconfirmed(ref u)
            if u.reasons.iter().any(|r| matches!(r, MismatchItem::VideoIdentityChanged { .. }))
    ));

    // 同一集 ep1 但直链分轨前 64 KiB 相同、其后内容不同 → PrefixMismatch
    let tampered_ep =
        format!("https://example.test/v/ep1?src={base}/tampered-lane.mp4&title=EpisodeOne");
    let out_tampered_ep = rt
        .block_on(service.replace_source(web_id, ReplaceInput::Pasted(tampered_ep)))
        .unwrap()
        .unwrap();
    assert!(matches!(
        out_tampered_ep,
        ReplaceOutcome::Unconfirmed(ref u) if u.reasons == vec![MismatchItem::PrefixMismatch]
    ));

    // 同一集 ep1 的新签名直链 → 核对通过，续传完成
    let fresh_ep = format!("https://example.test/v/ep1?src={base}/fresh-lane.mp4&title=EpisodeOne");
    let out_fresh_ep = rt
        .block_on(service.replace_source(web_id, ReplaceInput::Pasted(fresh_ep)))
        .unwrap()
        .unwrap();
    assert!(matches!(out_fresh_ep, ReplaceOutcome::Resumed(_)));
    assert_eq!(
        rt.block_on(wait_ended_at(&mut events, web_id, "partA-fresh-done")),
        Status::Done
    );
    assert_eq!(
        std::fs::read(downloads.join("EpisodeOne.mp4")).unwrap(),
        media_bytes
    );
    service.close().unwrap();
}

/// 带 `source_page` 的直链文件任务调用 `ReplaceInput::FromSourcePage` 经内置网页宿主捕获新签名直链，
/// 自动通过已下载区间比对后从断点续传完成。
#[test]
fn source_page_refresh_captures_fresh_download_url_and_resumes() {
    let dir = CleanupDir(scratch_dir("source-page-refresh"));
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let media_bytes = deterministic_bytes(160 * 1024, 99);
    let rt = Runtime::new().unwrap();
    let (service, mut events) = new_service(&dir);

    let ok_srv = Arc::new(media_bytes.clone());
    let base = rt.block_on(async {
        let ok_old = ok_srv.clone();
        let ok_fresh = ok_srv.clone();
        let app =
            axum::Router::new()
                .route(
                    "/old-lane.mp4",
                    axum::routing::any(move |method: Method, headers: HeaderMap| {
                        let data = ok_old.clone();
                        async move {
                            serve_expiring_at_offset(
                                &method,
                                &headers,
                                &data,
                                "video/mp4",
                                80 * 1024,
                                StatusCode::GONE,
                            )
                        }
                    }),
                )
                .route(
                    "/fresh-lane.mp4",
                    axum::routing::any(move |method: Method, headers: HeaderMap| {
                        let data = ok_fresh.clone();
                        async move {
                            serve_bytes_with_range(&method, &headers, &data, "video/mp4", true)
                        }
                    }),
                );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    struct RefreshPage {
        _keep: mpsc::UnboundedSender<PageEvent>,
    }
    impl Page for RefreshPage {
        fn cookies(
            &self,
            _: &Url,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<Cookie>, String>> + Send>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }
    struct RefreshHost {
        fresh_url: Url,
    }
    impl PageHost for RefreshHost {
        fn open(&self, _: TaskId, _: &Url, _: &Proxy) -> Option<PageSession> {
            let (tx, rx) = mpsc::unbounded_channel();
            let _ = tx.send(PageEvent::Download(self.fresh_url.clone()));
            Some(PageSession {
                events: rx,
                page: Box::new(RefreshPage { _keep: tx }),
            })
        }
    }

    service.set_page_host(
        Arc::new(RefreshHost {
            fresh_url: Url::parse(&format!("{base}/fresh-lane.mp4")).unwrap(),
        }),
        PagePace {
            decide_within: Duration::from_secs(5),
            adopt_after: Duration::from_millis(100),
            play_after: Duration::from_millis(200),
        },
    );

    let file_id = rt.block_on(async {
        let sub = BrowserSubmission {
            browser: BrowserKind::Chrome,
            url: Url::parse(&format!("{base}/old-lane.mp4")).unwrap(),
            headers: Vec::new(),
            cookies: Vec::new(),
            folder: downloads.clone(),
            source_page: Some(Url::parse("https://portal.test/download/page").unwrap()),
            filename: Some("portal-video.mp4".to_owned()),
            incognito: false,
            auto_categorize: false,
        };
        let task = service.add_from_browser(sub, 50).await.unwrap().unwrap();
        let id = task.id;
        assert!(matches!(
            wait_ended_at(&mut events, id, "partB-initial-expire").await,
            Status::Failed(_)
        ));
        id
    });

    let page_out = rt
        .block_on(service.replace_source(file_id, ReplaceInput::FromSourcePage))
        .unwrap()
        .unwrap();
    assert_eq!(page_out, ReplaceOutcome::OpeningPage);
    assert_eq!(
        rt.block_on(wait_ended_at(
            &mut events,
            file_id,
            "partB-page-refresh-done"
        )),
        Status::Done
    );
    assert_eq!(
        std::fs::read(downloads.join("portal-video.mp4")).unwrap(),
        media_bytes
    );

    service.close().unwrap();
}

/// 并发互斥与取消回归测试：
/// 慢速 `replace_source` 核对在途时，第二次 `replace_source` 与 `resume` 均立即返回 `Error::Running(id)`，
/// 调用 `pause(id)` 可实时取消在途核对且不触碰本地已下载的 64 KiB 进度，取消收尾后重新换源正常续传完成。
#[test]
fn concurrent_replace_source_and_resume_reject_with_running_and_pause_cancels() {
    let dir = CleanupDir(scratch_dir("concurrent-replace"));
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let payload = deterministic_bytes(160 * 1024, 99);

    let rt = Runtime::new().unwrap();
    let (service, mut events) = new_service(&dir);

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let payload_srv = Arc::new(payload.clone());
    let entered_srv = entered.clone();
    let release_srv = release.clone();

    let base = rt.block_on(async {
        let app = axum::Router::new()
            .route(
                "/old.bin",
                axum::routing::any({
                    let body = payload_srv.clone();
                    move |method: Method, headers: HeaderMap| {
                        let body = body.clone();
                        async move {
                            serve_expiring_at_offset(
                                &method,
                                &headers,
                                &body,
                                "application/octet-stream",
                                64 * 1024,
                                StatusCode::GONE,
                            )
                        }
                    }
                }),
            )
            .route(
                "/slow-new.bin",
                axum::routing::any({
                    let body = payload_srv.clone();
                    move |method: Method, headers: HeaderMap| {
                        let body = body.clone();
                        let entered = entered_srv.clone();
                        let release = release_srv.clone();
                        async move {
                            let released = release.notified();
                            tokio::pin!(released);
                            released.as_mut().enable();
                            entered.notify_one();
                            released.await;
                            serve_bytes_with_range(
                                &method,
                                &headers,
                                &body,
                                "application/octet-stream",
                                true,
                            )
                        }
                    }
                }),
            )
            .route(
                "/fast-new.bin",
                axum::routing::any({
                    let body = payload_srv.clone();
                    move |method: Method, headers: HeaderMap| {
                        let body = body.clone();
                        async move {
                            serve_bytes_with_range(
                                &method,
                                &headers,
                                &body,
                                "application/octet-stream",
                                true,
                            )
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    let id = rt.block_on(async {
        let mut pasted = service
            .paste(&format!("{base}/old.bin"), &downloads, 10)
            .await
            .unwrap();
        let id = pasted.remove(0).unwrap().id;
        assert!(matches!(
            wait_ended(&mut events, id).await,
            Status::Failed(_)
        ));
        id
    });

    rt.block_on(async {
        let waiter = entered.notified();
        let slow_handle =
            service.replace_source(id, ReplaceInput::Pasted(format!("{base}/slow-new.bin")));
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("慢速换源应已进入探测并持有运行占位");

        // 并发第二次换源与 resume 均须报 Error::Running(id)
        let second = service
            .replace_source(id, ReplaceInput::Pasted(format!("{base}/fast-new.bin")))
            .await
            .unwrap();
        assert!(
            matches!(second, Err(solen_app::Error::Running(rid)) if rid == id),
            "并发换源未互斥：{second:?}"
        );
        let resume_err = service.resume(id).unwrap_err();
        assert!(
            matches!(resume_err, solen_app::Error::Running(rid) if rid == id),
            "换源在途 resume 未互斥：{resume_err:?}"
        );

        // 调用 pause 立即取消在途慢速换源
        service.pause(id);
        let slow_res = tokio::time::timeout(Duration::from_secs(5), slow_handle)
            .await
            .expect("pause 应立即取消慢速换源")
            .unwrap();
        assert!(slow_res.is_err(), "取消后的换源不应成功：{slow_res:?}");
        release.notify_waiters();

        // 已下载 64 KiB 进度与旧地址均完好无损
        let saved = match service.inspect(id).await.unwrap().unwrap() {
            Some(Saved::File(s)) => s.bytes,
            other => panic!("已下进度异常：{other:?}"),
        };
        assert_eq!(saved, 64 * 1024);

        // 随后正常换源可续传直至完成
        let fast_out = service
            .replace_source(id, ReplaceInput::Pasted(format!("{base}/fast-new.bin")))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(fast_out, ReplaceOutcome::Resumed(_)));
        assert_eq!(wait_ended(&mut events, id).await, Status::Done);
    });

    assert_eq!(std::fs::read(downloads.join("old.bin")).unwrap(), payload);
    service.close().unwrap();
}

/// 回归验证（高 3 + 中 3 + 中 4 + 低 1 + 低 2）：
/// 1. 超过 64 KiB（80 KiB）且未知长度（chunked）的 `application/octet-stream` 伪装 SPA HTML 登录页被流式 4 KiB 首部嗅探拦截，绝不当成品写出；
/// 2. 已有续传记录的直链文件在远端被更新为不同大小但仍支持 Range 的非 HTML 新版二进制文件时，继续报 `FailureKind::SourceChanged`（`!is_expired_download`）；
/// 3. 非网页加密/语法类 `FailureKind::Malformed` 不误判为 `is_expired_download`；
/// 4. 新地址带 `Content-Disposition` 远端文件名时，`redownload_unconfirmed` 仍优先保持原任务主名自动编号另存；
/// 5. `set_headers` 更新请求头后自动清除陈旧 `unconfirmed_sources`；
/// 6. 初始不带任何敏感头的私密窗口任务（`incognito: true`）拒绝在持久化 WebView 打开来源页，且后续粘贴带 `Cookie` 的 cURL 换源时 `tasks.sqlite` 零敏感头落盘。
#[test]
fn large_chunked_html_sniff_source_changed_content_disposition_and_incognito_boundaries() {
    let dir = CleanupDir(scratch_dir("review-regressions"));
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let payload_v1 = deterministic_bytes(128 * 1024, 17);
    let payload_v2 = deterministic_bytes(160 * 1024, 29);

    // 构造 80 KiB（> 64 KiB）带大段内联脚本的 HTML 登录页，并以无 Content-Length 的 chunked 流 + application/octet-stream 返回
    let mut big_spa_html =
        String::from("<!DOCTYPE html><html><head><title>SSO Gate</title><script>");
    while big_spa_html.len() < 80 * 1024 {
        big_spa_html.push_str("window.__SSO_PADDING__ = '0123456789abcdef0123456789abcdef';\n");
    }
    big_spa_html.push_str("</script></head><body>Please sign in</body></html>");
    let big_spa_bytes = Arc::new(big_spa_html.into_bytes());

    #[derive(Clone)]
    enum EndpointState {
        PartialExpire,
        LargeChunkedOctetHtml,
        UpdatedBinaryV2,
    }
    let endpoint_state = Arc::new(Mutex::new(EndpointState::PartialExpire));

    let rt = Runtime::new().unwrap();
    let (service, mut events) = new_service(&dir);

    let st_srv = endpoint_state.clone();
    let v1_srv = Arc::new(payload_v1.clone());
    let v2_srv = Arc::new(payload_v2.clone());
    let html_srv = big_spa_bytes.clone();
    let old_cookies = Arc::new(AtomicUsize::new(0));
    let sent_to_old = old_cookies.clone();

    let base = rt.block_on(async {
        let app =
            axum::Router::new().fallback(move |method: Method, headers: HeaderMap, uri: Uri| {
                let st = st_srv.lock().unwrap().clone();
                let v1 = v1_srv.clone();
                let v2 = v2_srv.clone();
                let big_html = html_srv.clone();
                if uri.path() == "/app.pkg" && headers.contains_key(header::COOKIE) {
                    sent_to_old.fetch_add(1, Ordering::Relaxed);
                }
                async move {
                    match uri.path() {
                        "/app.pkg" => match st {
                            EndpointState::PartialExpire => serve_expiring_at_offset(
                                &method,
                                &headers,
                                &v1,
                                "application/octet-stream",
                                64 * 1024,
                                StatusCode::GONE,
                            ),
                            EndpointState::LargeChunkedOctetHtml => {
                                if method == Method::HEAD {
                                    return (
                                        StatusCode::OK,
                                        [(header::CONTENT_TYPE, "application/octet-stream")],
                                        Vec::<u8>::new(),
                                    )
                                        .into_response();
                                }
                                let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
                                    big_html.chunks(8192).map(|c| Ok(c.to_vec())).collect();
                                let stream = futures_util::stream::iter(chunks);
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(header::CONTENT_TYPE, "application/octet-stream")
                                    .body(axum::body::Body::from_stream(stream))
                                    .unwrap()
                            }
                            EndpointState::UpdatedBinaryV2 => serve_bytes_with_range(
                                &method,
                                &headers,
                                &v2,
                                "application/octet-stream",
                                true,
                            ),
                        },
                        "/cdn-with-disposition.pkg" => {
                            let mut resp = serve_bytes_with_range(
                                &method,
                                &headers,
                                &v2,
                                "application/octet-stream",
                                true,
                            );
                            resp.headers_mut().insert(
                                header::CONTENT_DISPOSITION,
                                "attachment; filename=\"remote-override-name.pkg\""
                                    .parse()
                                    .unwrap(),
                            );
                            resp
                        }
                        "/authed-fresh.pkg" => {
                            let ok = headers
                                .get(header::COOKIE)
                                .and_then(|v| v.to_str().ok())
                                .is_some_and(|c| c.contains("incog_token=topsecret"));
                            if !ok {
                                return StatusCode::FORBIDDEN.into_response();
                            }
                            serve_bytes_with_range(
                                &method,
                                &headers,
                                &v1,
                                "application/octet-stream",
                                true,
                            )
                        }
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    // 以初始无敏感头的私密窗口交接（incognito: true, headers: 空）创建任务，下完 64 KiB 后过期
    let id = rt.block_on(async {
        let sub = BrowserSubmission {
            browser: BrowserKind::Firefox,
            url: Url::parse(&format!("{base}/app.pkg")).unwrap(),
            headers: Vec::new(),
            cookies: Vec::new(),
            folder: downloads.clone(),
            source_page: Some(Url::parse("https://private.portal.test/releases").unwrap()),
            filename: Some("installer.pkg".to_owned()),
            incognito: true,
            auto_categorize: false,
        };
        let task = service.add_from_browser(sub, 100).await.unwrap().unwrap();
        let ended = wait_ended(&mut events, task.id).await;
        assert!(matches!(
            ended,
            Status::Failed(ref f) if f.kind == FailureKind::Status(410)
        ));
        task.id
    });

    // 1. 私密任务调用 FromSourcePage 必须拒绝在持久化 WebView 打开
    let page_err = rt
        .block_on(service.replace_source(id, ReplaceInput::FromSourcePage))
        .unwrap()
        .unwrap_err();
    assert!(
        page_err.to_string().contains("私密窗口任务"),
        "{page_err:?}"
    );

    // 2. 远端切为 80 KiB chunked application/octet-stream SPA HTML 登录页：
    //    无论继续还是作为换源目标，均须被 4 KiB 流式首部嗅探拦截为 HtmlPage / NotExpected，绝不当成品写出！
    *endpoint_state.lock().unwrap() = EndpointState::LargeChunkedOctetHtml;
    let html_replace = rt
        .block_on(service.replace_source(id, ReplaceInput::Pasted(format!("{base}/app.pkg"))))
        .unwrap()
        .unwrap();
    match html_replace {
        ReplaceOutcome::Unconfirmed(u) => {
            assert!(
                u.reasons.contains(&MismatchItem::HtmlPage {
                    for_playlist: false
                }),
                "80 KiB chunked HTML 登录页必须被识别为网页：{u:?}"
            );
        }
        other => panic!("80 KiB chunked HTML 登录页未被拦截：{other:?}"),
    }

    // 3. set_headers 修改请求头后自动清除陈旧 unconfirmed_sources
    service
        .set_headers(id, vec![("X-Custom".into(), "1".into())])
        .unwrap();
    assert!(service.unconfirmed_source(id).is_none());

    // 4. 换入带 Content-Disposition 文件名的异大小地址，点「重新下载 · 另存」仍严格保留原主名 installer 2.pkg
    let disp_replace = rt
        .block_on(service.replace_source(
            id,
            ReplaceInput::Pasted(format!("{base}/cdn-with-disposition.pkg")),
        ))
        .unwrap()
        .unwrap();
    match disp_replace {
        ReplaceOutcome::Unconfirmed(u) => {
            assert_eq!(u.suggested_save_as, "installer 2.pkg");
        }
        other => panic!("{other:?}"),
    }
    let redownloaded = rt
        .block_on(service.redownload_unconfirmed(id, 110))
        .unwrap()
        .unwrap();
    assert_eq!(
        rt.block_on(wait_ended(&mut events, redownloaded.id)),
        Status::Done
    );
    assert_eq!(
        std::fs::read(downloads.join("installer 2.pkg")).unwrap(),
        payload_v2
    );
    assert!(!downloads.join("remote-override-name.pkg").exists());

    // 5. 远端固定直链被更新为支持 Range 的新版不同大小二进制文件：直接 resume 报 SourceChanged（非地址过期）
    *endpoint_state.lock().unwrap() = EndpointState::UpdatedBinaryV2;
    service.resume(id).unwrap();
    let st_changed = rt.block_on(wait_ended(&mut events, id));
    assert!(
        matches!(st_changed, Status::Failed(ref f) if f.kind == FailureKind::SourceChanged),
        "支持 Range 的非 HTML 文件大小更新应报 SourceChanged，实际：{st_changed:?}"
    );
    assert!(!is_expired_download(&service.task(id).unwrap()));

    // 6. 初始无敏感头的私密任务粘贴带 Cookie 的 cURL 换源续传：成功下完且 SQLite 零 Cookie 持久化
    let curl_with_secret =
        format!("curl '{base}/authed-fresh.pkg' -H 'Cookie: incog_token=topsecret'");
    // 事务失败时旧地址、下载记录和对应的内存请求头必须一起保持不变。
    let db = rusqlite::Connection::open(dir.join("tasks.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_source BEFORE UPDATE OF url ON task
                      BEGIN SELECT RAISE(ABORT, 'reject source'); END;",
    )
    .unwrap();
    let job = service.task(id).unwrap().work_dir.unwrap().join("job.json");
    let old_record = std::fs::read(&job).unwrap();
    let rejected = rt
        .block_on(service.replace_source(id, ReplaceInput::Pasted(curl_with_secret.clone())))
        .unwrap()
        .unwrap_err();
    assert!(
        rejected.to_string().contains("reject source"),
        "{rejected:?}"
    );
    db.execute_batch("DROP TRIGGER reject_source").unwrap();
    drop(db);
    assert_eq!(std::fs::read(&job).unwrap(), old_record);
    assert_eq!(service.task(id).unwrap().spec.url.path(), "/app.pkg");
    service.resume(id).unwrap();
    assert!(
        matches!(rt.block_on(wait_ended(&mut events, id)), Status::Failed(ref f) if f.kind == FailureKind::SourceChanged)
    );
    assert_eq!(old_cookies.load(Ordering::Relaxed), 0);
    let resumed_incog = rt
        .block_on(service.replace_source(id, ReplaceInput::Pasted(curl_with_secret)))
        .unwrap()
        .unwrap();
    assert!(matches!(resumed_incog, ReplaceOutcome::Resumed(_)));
    let task_snapshot = service.task(id).unwrap();
    assert!(
        task_snapshot
            .spec
            .headers
            .iter()
            .all(|(k, v)| !k.eq_ignore_ascii_case("cookie") && !v.contains("topsecret")),
        "私密任务换源严禁将敏感 Cookie 暴露在持久化 TaskSpec 中：{:?}",
        task_snapshot.spec.headers
    );
    assert_eq!(rt.block_on(wait_ended(&mut events, id)), Status::Done);
    assert_eq!(
        std::fs::read(downloads.join("installer.pkg")).unwrap(),
        payload_v1
    );
    service.close().unwrap();
    drop(service);
    drop(events);

    // 直接打开底层 SQLite 文件核验 task.headers 列零敏感凭据残留
    let conn = rusqlite::Connection::open(dir.join("tasks.sqlite")).unwrap();
    let leaked_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM task WHERE lower(headers) LIKE '%cookie%' OR headers LIKE '%topsecret%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        leaked_count, 0,
        "tasks.sqlite 中不得写入任何私密任务换源 Cookie"
    );

    // 7. 核对非网页加密/语法类 FailureKind::Malformed 不误判为地址过期
    let mut sample_task = task_snapshot;
    sample_task.work_dir = Some(dir.join("dummy.hsdl"));
    sample_task.status = Status::Failed(solen_app::Failure {
        kind: FailureKind::Malformed,
        message:
            "数据校验失败（https://a.example/seg0.ts）：解密后填充不合法（key 不对或数据损坏）"
                .into(),
        detail: None,
    });
    assert!(!is_expired_download(&sample_task));
    sample_task.status = Status::Failed(solen_app::Failure {
        kind: FailureKind::Malformed,
        message:
            "解析播放列表 https://a.example/index.m3u8 失败：不是 HLS 播放列表：第一行应为 #EXTM3U"
                .into(),
        detail: None,
    });
    assert!(is_expired_download(&sample_task));
}

/// 回归验证（中 1 + 中 2 + 中 3）：
/// 1. 含 `#EXT-X-GAP` 分片的 `audio_only` 点播流换源：分片计数准确扣除 `gaps`，换入 XML 错误页（损坏 MPD）归入 `Unconfirmed(PlanMismatch)` 而非抛硬错误；
/// 2. 对 `Kind::Hls`（自定义标题 + `audio_only: true` `.m4a`）执行 `redownload_unconfirmed` 完整保留标题与纯音频 `.m4a` 输出形态；
/// 3. `FromSourcePage` 内置网页过滤 `< 5 MiB` 背景小杂流、无视对独立签名 URL 点 `LoggedIn` 重打旧过期地址，直到捕获到匹配流才自动关页续传。
#[test]
fn hls_gap_audio_only_redownload_and_source_page_stream_filtering() {
    let dir = CleanupDir(scratch_dir("hls-gap-and-stream-filter"));
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let fixtures = workspace_root().join("tests/fixtures/media/ts_a");
    let seg0 = std::fs::read(fixtures.join("seg0.ts")).unwrap();
    let seg1 = std::fs::read(fixtures.join("seg1.ts")).unwrap();

    let rt = Runtime::new().unwrap();
    let (service, mut events) = new_service(&dir);

    let seg1_gate = Arc::new(Notify::new());
    let old_expired = Arc::new(Mutex::new(false));
    let media_with_gap = "#EXTM3U\n#EXT-X-VERSION:8\n#EXT-X-TARGETDURATION:2\n\
        #EXTINF:1.0,\nseg0.ts\n\
        #EXT-X-GAP\n#EXTINF:1.0,\ngap.ts\n\
        #EXTINF:1.0,\nseg1.ts\n\
        #EXT-X-ENDLIST\n";
    let media_three_segs = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.0,\nseg0.ts\n#EXTINF:1.0,\nseg1.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:1.0,\nseg0.ts\n#EXT-X-ENDLIST\n";
    let xml_access_denied = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><MPD><BrokenTag></MPD>";

    let gate_srv = seg1_gate.clone();
    let exp_srv = old_expired.clone();
    let s0 = seg0.clone();
    let s1 = seg1.clone();
    let base = rt.block_on(async {
        let app = axum::Router::new().fallback(move |uri: Uri| {
            let path = uri.path().trim_start_matches('/').to_owned();
            let gate = gate_srv.clone();
            let expired = exp_srv.clone();
            let seg0 = s0.clone();
            let seg1 = s1.clone();
            async move {
                if path.starts_with("old/") && *expired.lock().unwrap() {
                    return StatusCode::GONE.into_response();
                }
                if path == "old/seg1.ts" {
                    gate.notified().await;
                }
                match path.as_str() {
                    "portal-page" => (
                        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                        "<!DOCTYPE html><html><head><title>Keynote Talk</title></head><body>Audio</body></html>",
                    )
                        .into_response(),
                    "old/audio.m3u8" | "fresh/manifest(format=m3u8-aapl)" => (
                        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        media_with_gap,
                    )
                        .into_response(),
                    "other/podcast_3.m3u8" => (
                        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        media_three_segs,
                    )
                        .into_response(),
                    "bad/broken.mpd" => (
                        [(header::CONTENT_TYPE, "application/dash+xml")],
                        xml_access_denied,
                    )
                        .into_response(),
                    "ads/tiny.mp4" => (
                        [
                            (header::CONTENT_TYPE, "video/mp4"),
                            (header::CONTENT_LENGTH, "2048"),
                        ],
                        vec![0u8; 2048],
                    )
                        .into_response(),
                    "old/seg0.ts" | "fresh/seg0.ts" | "other/seg0.ts" => {
                        ([(header::CONTENT_TYPE, "video/mp2t")], seg0).into_response()
                    }
                    "old/seg1.ts" | "fresh/seg1.ts" | "other/seg1.ts" => {
                        ([(header::CONTENT_TYPE, "video/mp2t")], seg1).into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    struct InitialCapturePage {
        _keep: mpsc::UnboundedSender<PageEvent>,
    }
    impl Page for InitialCapturePage {
        fn cookies(
            &self,
            _: &Url,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<Cookie>, String>> + Send>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }
    struct InitialCaptureHost {
        old_audio_url: Url,
    }
    impl PageHost for InitialCaptureHost {
        fn open(&self, _: TaskId, _: &Url, _: &Proxy) -> Option<PageSession> {
            let (tx, rx) = mpsc::unbounded_channel();
            let _ = tx.send(PageEvent::Verdict(solen_app::Verdict::Page));
            let _ = tx.send(PageEvent::Title("Keynote Talk".to_owned()));
            let _ = tx.send(PageEvent::Stream(Box::new(solen_app::page::Stream {
                url: self.old_audio_url.clone(),
                frame: None,
                agent: String::new(),
                top: None,
                label: None,
            })));
            Some(PageSession {
                events: rx,
                page: Box::new(InitialCapturePage { _keep: tx }),
            })
        }
    }
    service.set_page_host(
        Arc::new(InitialCaptureHost {
            old_audio_url: Url::parse(&format!("{base}/old/audio.m3u8")).unwrap(),
        }),
        PagePace {
            decide_within: Duration::from_secs(5),
            adopt_after: Duration::from_millis(40),
            play_after: Duration::from_millis(200),
        },
    );

    // 开启开始前确认，从来源网页捕获带网页标题 Keynote Talk 的流并选 audio_only: true（定下输出 Keynote Talk.m4a 与 source_page）
    service.set_confirm_before_start(true).unwrap();
    let id = rt.block_on(async {
        let mut pasted = service
            .paste(&format!("{base}/portal-page"), &downloads, 200)
            .await
            .unwrap();
        let id = pasted.remove(0).unwrap().id;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(Event::Stage {
                    id: sid,
                    stage: Some(stage),
                }) = events.recv().await
                    && sid == id
                    && matches!(*stage, Stage::Asking(Offer::Confirm(_)))
                {
                    break;
                }
            }
        })
        .await
        .expect("等待确认阶段超时");

        service
            .choose(
                id,
                Answer::Hls {
                    preference: hs_m3u8_core::hls::Preference::default(),
                    output: OutputKind::Mp4,
                    subtitles: solen_app::SubtitleDelivery::default(),
                    audio_only: true,
                    folder: downloads.clone(),
                    clip: None,
                    live_options: Default::default(),
                },
            )
            .unwrap();

        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(Event::Progress {
                    id: pid, progress, ..
                }) = events.recv().await
                    && pid == id
                    && progress.segments.done >= 1
                {
                    break;
                }
            }
        })
        .await
        .expect("等待第 1 片下载完成超时");

        service.pause(id);
        seg1_gate.notify_waiters();
        assert_eq!(wait_ended(&mut events, id).await, Status::Paused);
        *old_expired.lock().unwrap() = true;
        service.resume(id).unwrap();
        let ended = wait_ended(&mut events, id).await;
        assert!(matches!(
            ended,
            Status::Failed(ref f) if f.kind == FailureKind::Status(410)
        ));
        id
    });
    service.set_confirm_before_start(false).unwrap();

    // 1. 换入损坏 MPD XML → 归入 Unconfirmed(PlanMismatch) 而非抛硬错误，且建议另存为 Keynote Talk 2.m4a
    let out_mpd = rt
        .block_on(
            service.replace_source(id, ReplaceInput::Pasted(format!("{base}/bad/broken.mpd"))),
        )
        .unwrap()
        .unwrap();
    match out_mpd {
        ReplaceOutcome::Unconfirmed(u) => {
            assert_eq!(u.reasons, vec![MismatchItem::PlanMismatch]);
            assert_eq!(u.suggested_save_as, "Keynote Talk 2.m4a");
        }
        other => panic!("损坏 MPD 应归入 Unconfirmed：{other:?}"),
    }

    // 2. 用 3 片的新音频清单触发 PlanMismatch 未确认后执行「重新下载 · 另存」，验证新任务继承原网页标题与 audio_only 输出 Keynote Talk 2.m4a（不退化为 podcast_3.mp4！）
    let out_other = rt
        .block_on(service.replace_source(
            id,
            ReplaceInput::Pasted(format!("{base}/other/podcast_3.m3u8")),
        ))
        .unwrap()
        .unwrap();
    assert!(matches!(
        out_other,
        ReplaceOutcome::Unconfirmed(ref u)
            if u.reasons == vec![MismatchItem::PlanMismatch]
                && u.suggested_save_as == "Keynote Talk 2.m4a"
    ));
    let redownloaded_audio = rt
        .block_on(service.redownload_unconfirmed(id, 205))
        .unwrap()
        .unwrap();
    assert_eq!(
        rt.block_on(wait_ended(&mut events, redownloaded_audio.id)),
        Status::Done
    );
    assert!(
        downloads.join("Keynote Talk 2.m4a").exists(),
        "另存重下的 HLS 任务必须继承原网页标题与 audio_only 形态输出 Keynote Talk 2.m4a"
    );

    // 3. 随后对原任务 id 调用 FromSourcePage：验证内置网页忽略 2 KiB 背景小杂流、忽略误点 LoggedIn 重打旧过期 URL，
    //    直到 180ms 后捕获无 .m3u8 后缀的 Smooth Streaming 清单（含 #EXT-X-GAP 扣减分片数一致）才自动关页续传完成 Keynote Talk.m4a！
    struct StreamFilterPage {
        _keep: mpsc::UnboundedSender<PageEvent>,
    }
    impl Page for StreamFilterPage {
        fn cookies(
            &self,
            _: &Url,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<Cookie>, String>> + Send>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }
    struct StreamFilterHost {
        noise_url: Url,
        manifest_no_ext_url: Url,
        tx_slot: Arc<Mutex<Option<mpsc::UnboundedSender<PageEvent>>>>,
    }
    impl PageHost for StreamFilterHost {
        fn open(&self, _: TaskId, _: &Url, _: &Proxy) -> Option<PageSession> {
            let (tx, rx) = mpsc::unbounded_channel();
            // 先推送一条 2 KiB 背景小视频杂流：绝不能误关网页！
            let _ = tx.send(PageEvent::Stream(Box::new(solen_app::page::Stream {
                url: self.noise_url.clone(),
                frame: None,
                agent: String::new(),
                top: None,
                label: None,
            })));
            *self.tx_slot.lock().unwrap() = Some(tx.clone());
            let delayed_url = self.manifest_no_ext_url.clone();
            let slot = self.tx_slot.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(180));
                if let Some(sender) = slot.lock().unwrap().as_ref() {
                    let _ = sender.send(PageEvent::Stream(Box::new(solen_app::page::Stream {
                        url: delayed_url,
                        frame: None,
                        agent: String::new(),
                        top: None,
                        label: None,
                    })));
                }
            });
            Some(PageSession {
                events: rx,
                page: Box::new(StreamFilterPage { _keep: tx }),
            })
        }
    }

    let tx_slot = Arc::new(Mutex::new(None));
    service.set_page_host(
        Arc::new(StreamFilterHost {
            noise_url: Url::parse(&format!("{base}/ads/tiny.mp4")).unwrap(),
            manifest_no_ext_url: Url::parse(&format!("{base}/fresh/manifest(format=m3u8-aapl)"))
                .unwrap(),
            tx_slot,
        }),
        PagePace::default(),
    );

    let opened = rt
        .block_on(service.replace_source(id, ReplaceInput::FromSourcePage))
        .unwrap()
        .unwrap();
    assert_eq!(opened, ReplaceOutcome::OpeningPage);
    rt.block_on(async {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = service.choose(id, Answer::LoggedIn);
        assert_eq!(wait_ended(&mut events, id).await, Status::Done);
    });
    assert!(downloads.join("Keynote Talk.m4a").exists());

    service.close().unwrap();
}

/// 协议第 2 版衔接回归测试（Rebase 清单 #3）：
/// 当 `Kind::Web` 任务绑定的 `plugin_account` 已退登（不在 `plugin_account` 表中）时，
/// 调用 `replace_source` 必须直接在宿主内存短路转入 `Status::Waiting(Ask::AccountRequired)`，
/// 严禁调用 `runner.resolve` 在磁盘复活孤儿账号目录。
#[test]
fn web_replace_short_circuits_to_account_required_when_bound_account_logged_out() {
    let dir = CleanupDir(scratch_dir("web-logged-out-account"));
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let media_bytes = deterministic_bytes(128 * 1024, 55);
    let rt = Runtime::new().unwrap();
    let (service, mut events) = new_service_with_example_plugin(&rt, &dir);

    let ok_srv = Arc::new(media_bytes);
    let base = rt.block_on(async {
        let app = axum::Router::new().route(
            "/exp-lane.mp4",
            axum::routing::any(move |method: Method, headers: HeaderMap| {
                let data = ok_srv.clone();
                async move {
                    serve_expiring_at_offset(
                        &method,
                        &headers,
                        &data,
                        "video/mp4",
                        64 * 1024,
                        StatusCode::GONE,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    let web_url = format!("https://example.test/v/ep9?src={base}/exp-lane.mp4&title=AccountBound");
    let web_id = rt.block_on(async {
        let mut pasted = service.paste(&web_url, &downloads, 1).await.unwrap();
        let id = pasted.remove(0).unwrap().id;
        assert!(matches!(
            wait_ended(&mut events, id).await,
            Status::Failed(_)
        ));
        id
    });
    service.close().unwrap();
    drop(service);
    drop(events);

    {
        let conn = rusqlite::Connection::open(dir.join("tasks.sqlite")).unwrap();
        conn.execute(
            "UPDATE task SET plugin_account = 'orphan-acc' WHERE id = ?1",
            [web_id.0],
        )
        .unwrap();
    }

    let (service2, _events2) = new_service_with_example_plugin(&rt, &dir);
    let outcome = rt
        .block_on(service2.replace_source(web_id, ReplaceInput::ReResolvePlugin))
        .unwrap()
        .unwrap();
    match outcome {
        ReplaceOutcome::Resumed(updated) => {
            assert_eq!(
                updated.status,
                Status::Waiting(solen_app::Ask::AccountRequired)
            );
            assert_eq!(
                updated.account_wait.as_ref().map(|w| &w.target),
                Some(&solen_app::AccountWaitTarget::Specific("orphan-acc".into()))
            );
        }
        other => panic!("绑定账号已退登时必须短路转入 AccountRequired：{other:?}"),
    }
    let orphan_dir = dir
        .join("plugins")
        .join("data")
        .join("example")
        .join("accounts")
        .join("orphan-acc");
    assert!(
        !orphan_dir.exists(),
        "严禁复活已退登账号的孤儿磁盘目录：{}",
        orphan_dir.display()
    );
    service2.close().unwrap();
}

#[test]
fn local_hls_output_target_replace_source_verifies_segments_without_mp4_merge_check() {
    let dir = CleanupDir(scratch_dir("local-hls-output-replace"));
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let fixtures = workspace_root().join("tests/fixtures/media/ts_a");
    let seg0 = std::fs::read(fixtures.join("seg0.ts")).unwrap();
    let seg1 = std::fs::read(fixtures.join("seg1.ts")).unwrap();

    let rt = Runtime::new().unwrap();
    let (service, mut events) = new_service(&dir);
    let old_expired = Arc::new(Mutex::new(false));
    let seg1_gate = Arc::new(Notify::new());

    let gate_srv = seg1_gate.clone();
    let exp_srv = old_expired.clone();
    let base = rt.block_on(async {
        let playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.0,\nseg0.ts\n#EXTINF:1.0,\nseg1.ts\n#EXT-X-ENDLIST\n";
        let app = axum::Router::new().fallback(move |uri: Uri| {
            let path = uri.path().trim_start_matches('/').to_owned();
            let gate = gate_srv.clone();
            let expired = exp_srv.clone();
            let seg0 = seg0.clone();
            let seg1 = seg1.clone();
            async move {
                if path.starts_with("old/") && *expired.lock().unwrap() {
                    return StatusCode::GONE.into_response();
                }
                if path == "old/seg1.ts" {
                    gate.notified().await;
                }
                match path.as_str() {
                    "old/local.m3u8" | "fresh/local.m3u8" => (
                        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        playlist,
                    )
                        .into_response(),
                    "old/seg0.ts" | "fresh/seg0.ts" => (StatusCode::OK, seg0).into_response(),
                    "old/seg1.ts" | "fresh/seg1.ts" => (StatusCode::OK, seg1).into_response(),
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    service.set_confirm_before_start(true).unwrap();

    let id = rt.block_on(async {
        let mut pasted = service
            .paste(&format!("{base}/old/local.m3u8"), &downloads, 10)
            .await
            .unwrap();
        let id = pasted.remove(0).unwrap().id;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(Event::Stage {
                    id: sid,
                    stage: Some(stage),
                }) = events.recv().await
                    && sid == id
                    && matches!(*stage, Stage::Asking(Offer::Confirm(_)))
                {
                    break;
                }
            }
        })
        .await
        .expect("等待确认阶段超时");

        service
            .choose(
                id,
                Answer::Hls {
                    preference: hs_m3u8_core::hls::Preference::default(),
                    output: OutputKind::Hls,
                    subtitles: solen_app::SubtitleDelivery::default(),
                    audio_only: false,
                    folder: downloads.clone(),
                    clip: None,
                    live_options: Default::default(),
                },
            )
            .unwrap();

        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(Event::Progress {
                    id: pid, progress, ..
                }) = events.recv().await
                    && pid == id
                    && progress.segments.done >= 1
                {
                    break;
                }
            }
        })
        .await
        .expect("等待首片完成超时");

        service.pause(id);
        seg1_gate.notify_waiters();
        assert_eq!(wait_ended(&mut events, id).await, Status::Paused);
        *old_expired.lock().unwrap() = true;
        service.resume(id).unwrap();
        assert!(matches!(
            wait_ended(&mut events, id).await,
            Status::Failed(_)
        ));
        id
    });

    let outcome = rt
        .block_on(
            service.replace_source(id, ReplaceInput::Pasted(format!("{base}/fresh/local.m3u8"))),
        )
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, ReplaceOutcome::Resumed(_)));
    let ended = rt.block_on(wait_ended(&mut events, id));
    assert_eq!(ended, Status::Done);
    assert!(downloads.join("local").join("index.m3u8").is_file());
    service.close().unwrap();
}

struct CountedRangeStream {
    rx: mpsc::Receiver<Result<axum::body::Bytes, std::convert::Infallible>>,
}

impl futures_util::Stream for CountedRangeStream {
    type Item = Result<axum::body::Bytes, std::convert::Infallible>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

fn read_saved_ranges(work_dir: &Path) -> Vec<(u64, u64)> {
    let raw = std::fs::read(work_dir.join("ranges.json")).expect("ranges.json 应已存在");
    let val: serde_json::Value = serde_json::from_slice(&raw).expect("ranges.json 应为合法 JSON");
    val["ranges"]
        .as_array()
        .expect("ranges 字段应为数组")
        .iter()
        .map(|pair| {
            let arr = pair.as_array().expect("每个区间应为二元组");
            (arr[0].as_u64().unwrap(), arr[1].as_u64().unwrap())
        })
        .collect()
}

fn overlap_with_ranges(ranges: &[(u64, u64)], start: u64, end_exclusive: u64) -> u64 {
    let mut sum = 0u64;
    for &(rs, re) in ranges {
        let s = start.max(rs);
        let e = end_exclusive.min(re);
        if e > s {
            sum += e - s;
        }
    }
    sum
}

/// 以每块 4 KiB 的流式响应返回指定 Range，并仅在每块实际被客户端接收时累加与真实 `saved_ranges` 重叠的字节，
/// 既避免 `Engine::identify` 开放区间 `Range: bytes=0-` 虚记未发送字节，也避免把多连接续传补稀疏空洞误算为复核流量。
fn serve_counted_range_stream(
    method: &Method,
    headers: &HeaderMap,
    body: Arc<Vec<u8>>,
    content_type: &str,
    saved_ranges: Vec<(u64, u64)>,
    counter: Option<(Arc<AtomicU64>, Arc<AtomicU64>)>,
) -> Response {
    let total = body.len();
    if *method == Method::HEAD {
        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, content_type.to_owned()),
                (header::ACCEPT_RANGES, "bytes".to_owned()),
                (header::CONTENT_LENGTH, total.to_string()),
            ],
            Vec::<u8>::new(),
        )
            .into_response();
    }
    let (start, end, status, open_ended) = if let Some(raw_range) =
        headers.get(header::RANGE).and_then(|v| v.to_str().ok())
        && let Some(spec) = raw_range.strip_prefix("bytes=")
        && let Some((start_s, end_s)) = spec.split_once('-')
        && let Ok(start) = start_s.trim().parse::<usize>()
    {
        if start >= total {
            return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        }
        let open_ended = end_s.trim().is_empty();
        let end = if open_ended {
            total - 1
        } else {
            end_s
                .trim()
                .parse::<usize>()
                .unwrap_or(total - 1)
                .min(total - 1)
        };
        (start, end, StatusCode::PARTIAL_CONTENT, open_ended)
    } else {
        (0, total - 1, StatusCode::OK, true)
    };
    let len = end - start + 1;
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        let mut pos = start;
        while pos <= end {
            let chunk_end = (pos + 4096 - 1).min(end);
            let chunk = axum::body::Bytes::copy_from_slice(&body[pos..=chunk_end]);
            if tx.send(Ok(chunk)).await.is_err() {
                break;
            }
            if let Some((ref closed_counter, ref stream_counter)) = counter {
                let overlap =
                    overlap_with_ranges(&saved_ranges, pos as u64, (chunk_end as u64) + 1);
                if overlap > 0 {
                    stream_counter.fetch_add(overlap, Ordering::Relaxed);
                    if !open_ended {
                        closed_counter.fetch_add(overlap, Ordering::Relaxed);
                    } else if chunk_end + 1 >= start + 32 * 1024
                        && (chunk_end + 1 - start).is_multiple_of(32 * 1024)
                    {
                        // 给回环对端（如 Linux lo 大发送窗）留出 FIN/RST 投递时间，
                        // 避免 identify/start_file 元数据探测断连前服务端向内核缓冲区多塞入数 MiB。
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
            }
            pos = chunk_end + 1;
        }
    });
    let mut builder = axum::http::Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, len.to_string());
    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{total}"),
        );
    }
    builder
        .body(axum::body::Body::from_stream(CountedRangeStream { rx }))
        .unwrap()
}

/// 多连接分段下载的过期门闩：等待前序分段写盘达标后再对 `start >= cutoff` 的尾段请求放行过期响应，
/// 消除尾段连接率先收到 `410` 取消在途前序连接导致的落盘字节数竞态。
struct ExpireGate {
    open: std::sync::atomic::AtomicBool,
    notify: Notify,
}

impl ExpireGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            open: std::sync::atomic::AtomicBool::new(false),
            notify: Notify::new(),
        })
    }

    fn release(&self) {
        self.open.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    async fn wait(&self) {
        if self.open.load(Ordering::Acquire) {
            return;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.open.load(Ordering::Acquire) {
            return;
        }
        notified.await;
    }
}

async fn serve_expiring_at_offset_gated(
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    content_type: &str,
    cutoff: usize,
    expired_code: StatusCode,
    gate: &ExpireGate,
) -> Response {
    if *method != Method::HEAD
        && let Some(raw_range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
        && let Some(spec) = raw_range.strip_prefix("bytes=")
        && let Some((start_s, _)) = spec.split_once('-')
        && let Ok(start) = start_s.trim().parse::<usize>()
        && start >= cutoff
    {
        gate.wait().await;
    }
    serve_expiring_at_offset(method, headers, body, content_type, cutoff, expired_code)
}

async fn wait_saved_and_expire(
    events: &mut Events,
    id: TaskId,
    min_bytes: u64,
    gate: &ExpireGate,
    label: &str,
) -> Status {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match events.recv().await.expect("事件通道不应关闭") {
                Event::FileProgress { id: pid, progress }
                    if pid == id && progress.bytes >= min_bytes =>
                {
                    gate.release();
                }
                Event::Ended {
                    id: eid, status, ..
                } if eid == id => return status,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("等待落盘达标并触发过期结束超时（{label}）"))
}

/// 场景 B：大文件（6 MiB）按校验器强度三级续传与换源复核，消除全量双重重读：
/// - 一级（同 URL + 强 ETag）：恢复续传时对已落盘区间的真实流式复核流量 <= 96 KiB（64 KiB 尾块 If-Range + identify 首块）；
/// - 二级（跨签名 URL + expected_checksum 且全局 ChecksumMode::Off）：
///   换源到完成期间真实流式复核流量 <= 544 KiB（零双重校验），不发 WeakResumeVerified，且完成后强制执行全文件哈希终验；
/// - 三级（无强 ETag 且无预设摘要）：触发 `Event::WeakResumeVerified`，同前缀中段篡改被 100% 拦截且原进度不动，
///   开启 `strict_full` 可拦截落在抽样窗间隙内的单字节篡改。
#[test]
fn tiered_resume_and_replace_bounds_overhead_and_enforces_integrity() {
    let dir = CleanupDir(scratch_dir("tiered-resume-b"));
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    const TOTAL: usize = 6 * 1024 * 1024;
    const CUTOFF: u64 = 5 * 1024 * 1024; // >83% 已落盘
    let payload = Arc::new(deterministic_bytes(TOTAL, 77));
    let expected_sha256 = solen_app::sha256_hex(&payload);

    // 篡改 1：按 tier3 实际落盘进度动态构造尾窗篡改（无论并发取消落在哪一字节，尾窗必在抽样窗内）
    let mid_tampered = Arc::new(Mutex::new((*payload).clone()));

    // 篡改 2：落在首窗 [0, 64 KiB) 与第二窗之间（256 KiB 处，抽样窗间隙内），用于验证 strict_full
    let mut gap_tampered = (*payload).clone();
    gap_tampered[256 * 1024] ^= 0xA5;
    let gap_tampered = Arc::new(gap_tampered);

    let rt = Runtime::new().unwrap();
    let (service, mut events) = new_service(&dir);

    let tier1_reopen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tier1_recheck_bytes = Arc::new(AtomicU64::new(0));
    let tier1_stream_bytes = Arc::new(AtomicU64::new(0));
    let tier2_recheck_bytes = Arc::new(AtomicU64::new(0));
    let tier2_stream_bytes = Arc::new(AtomicU64::new(0));
    let tier3_weak_recheck_bytes = Arc::new(AtomicU64::new(0));
    let tier3_stream_bytes = Arc::new(AtomicU64::new(0));
    let tier1_saved_ranges: Arc<Mutex<Vec<(u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let tier2_saved_ranges: Arc<Mutex<Vec<(u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let tier3_saved_ranges: Arc<Mutex<Vec<(u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let tier2_old_expired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tier3_old_expired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tier1_expire_gate = ExpireGate::new();
    let tier2_expire_gate = ExpireGate::new();
    let tier3_expire_gate = ExpireGate::new();

    let base = rt.block_on({
        let payload = payload.clone();
        let mid_tampered = mid_tampered.clone();
        let gap_tampered = gap_tampered.clone();
        let tier1_reopen = tier1_reopen.clone();
        let tier1_recheck_bytes = tier1_recheck_bytes.clone();
        let tier1_stream_bytes = tier1_stream_bytes.clone();
        let tier2_recheck_bytes = tier2_recheck_bytes.clone();
        let tier2_stream_bytes = tier2_stream_bytes.clone();
        let tier3_weak_recheck_bytes = tier3_weak_recheck_bytes.clone();
        let tier3_stream_bytes = tier3_stream_bytes.clone();
        let tier1_saved_ranges = tier1_saved_ranges.clone();
        let tier2_saved_ranges = tier2_saved_ranges.clone();
        let tier3_saved_ranges = tier3_saved_ranges.clone();
        let tier2_old_expired = tier2_old_expired.clone();
        let tier3_old_expired = tier3_old_expired.clone();
        let tier1_expire_gate = tier1_expire_gate.clone();
        let tier2_expire_gate = tier2_expire_gate.clone();
        let tier3_expire_gate = tier3_expire_gate.clone();
        async move {
            let app = axum::Router::new().fallback(
                move |method: Method, headers: HeaderMap, uri: Uri| {
                    let payload = payload.clone();
                    let mid_tampered = mid_tampered.clone();
                    let gap_tampered = gap_tampered.clone();
                    let tier1_reopen = tier1_reopen.clone();
                    let tier1_recheck_bytes = tier1_recheck_bytes.clone();
                    let tier1_stream_bytes = tier1_stream_bytes.clone();
                    let tier2_recheck_bytes = tier2_recheck_bytes.clone();
                    let tier2_stream_bytes = tier2_stream_bytes.clone();
                    let tier3_weak_recheck_bytes = tier3_weak_recheck_bytes.clone();
                    let tier3_stream_bytes = tier3_stream_bytes.clone();
                    let tier1_saved_ranges = tier1_saved_ranges.clone();
                    let tier2_saved_ranges = tier2_saved_ranges.clone();
                    let tier3_saved_ranges = tier3_saved_ranges.clone();
                    let tier2_old_expired = tier2_old_expired.clone();
                    let tier3_old_expired = tier3_old_expired.clone();
                    let tier1_expire_gate = tier1_expire_gate.clone();
                    let tier2_expire_gate = tier2_expire_gate.clone();
                    let tier3_expire_gate = tier3_expire_gate.clone();
                    async move {
                        match uri.path() {
                            "/tier1.bin" => {
                                let mut resp = if !tier1_reopen.load(Ordering::Relaxed) {
                                    serve_expiring_at_offset_gated(
                                        &method,
                                        &headers,
                                        &payload,
                                        "application/zip",
                                        CUTOFF as usize,
                                        StatusCode::GONE,
                                        &tier1_expire_gate,
                                    )
                                    .await
                                } else {
                                    serve_counted_range_stream(
                                        &method,
                                        &headers,
                                        payload,
                                        "application/zip",
                                        tier1_saved_ranges.lock().unwrap().clone(),
                                        Some((tier1_recheck_bytes, tier1_stream_bytes)),
                                    )
                                };
                                resp.headers_mut()
                                    .insert(header::ETAG, "\"tier1-strong\"".parse().unwrap());
                                resp
                            }
                            "/tier2-old.bin" => {
                                if tier2_old_expired.load(Ordering::Relaxed) {
                                    return (StatusCode::GONE, "expired").into_response();
                                }
                                serve_expiring_at_offset_gated(
                                    &method,
                                    &headers,
                                    &payload,
                                    "application/zip",
                                    CUTOFF as usize,
                                    StatusCode::GONE,
                                    &tier2_expire_gate,
                                )
                                .await
                            }
                            "/tier2-fresh.bin" => serve_counted_range_stream(
                                &method,
                                &headers,
                                payload,
                                "application/zip",
                                tier2_saved_ranges.lock().unwrap().clone(),
                                Some((tier2_recheck_bytes, tier2_stream_bytes)),
                            ),
                            "/tier3-old.bin" => {
                                if tier3_old_expired.load(Ordering::Relaxed) {
                                    return (StatusCode::GONE, "expired").into_response();
                                }
                                serve_expiring_at_offset_gated(
                                    &method,
                                    &headers,
                                    &payload,
                                    "application/zip",
                                    CUTOFF as usize,
                                    StatusCode::GONE,
                                    &tier3_expire_gate,
                                )
                                .await
                            }
                            "/tier3-mid-tampered.bin" => {
                                let data = mid_tampered.lock().unwrap().clone();
                                serve_bytes_with_range(
                                    &method,
                                    &headers,
                                    &data,
                                    "application/zip",
                                    true,
                                )
                            }
                            "/tier3-gap-tampered.bin" => serve_bytes_with_range(
                                &method,
                                &headers,
                                &gap_tampered,
                                "application/zip",
                                true,
                            ),
                            "/tier3-fresh.bin" => serve_counted_range_stream(
                                &method,
                                &headers,
                                payload,
                                "application/zip",
                                tier3_saved_ranges.lock().unwrap().clone(),
                                Some((tier3_weak_recheck_bytes, tier3_stream_bytes)),
                            ),
                            _ => StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                },
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            format!("http://{addr}")
        }
    });

    // 1. 一级：同 URL + 强 ETag 断流续传 -> 真实流式重读已落盘区间流量 <= 96 KiB
    let t1_saved = rt.block_on(async {
        let mut pasted = service
            .paste(&format!("{base}/tier1.bin"), &downloads, 1)
            .await
            .unwrap();
        let id = pasted.remove(0).unwrap().id;
        assert!(matches!(
            wait_saved_and_expire(&mut events, id, CUTOFF, &tier1_expire_gate, "tier1-break").await,
            Status::Failed(_)
        ));
        let saved = match service.inspect(id).await.unwrap().unwrap() {
            Some(Saved::File(s)) => s.bytes,
            other => panic!("tier1 应已有落盘进度：{other:?}"),
        };
        assert_eq!(
            saved, CUTOFF,
            "tier1 首次应完整落盘前 {CUTOFF} B，实测 {saved}"
        );
        let ranges = read_saved_ranges(service.task(id).unwrap().work_dir.as_deref().unwrap());
        *tier1_saved_ranges.lock().unwrap() = ranges;
        tier1_reopen.store(true, Ordering::Relaxed);
        service.resume(id).unwrap();
        assert_eq!(
            wait_ended_at(&mut events, id, "tier1-done").await,
            Status::Done
        );
        saved
    });
    assert!(
        tier1_recheck_bytes.load(Ordering::Relaxed) <= 64 * 1024,
        "一级续传（已下 {t1_saved} B）闭区间复核流量应 <= 64 KiB，实测 {}",
        tier1_recheck_bytes.load(Ordering::Relaxed)
    );
    let t1_stream = tier1_stream_bytes.load(Ordering::Relaxed);
    assert!(
        t1_stream <= 512 * 1024 && t1_stream < t1_saved,
        "一级续传（含 identify 首部缓冲）总重叠流式流量应 <= 512 KiB 且低于已落盘进度 {t1_saved} B，实测 {t1_stream}"
    );
    assert_eq!(
        std::fs::read(downloads.join("tier1.bin")).unwrap(),
        *payload
    );

    // 2. 二级：无强 ETag 但带 expected_checksum + 全局 ChecksumMode::Off
    //    -> 真实流式复核流量 <= 544 KiB（零双重校验）、不发 WeakResumeVerified 且完成后强制算出 SHA-256 终验
    service.set_checksum(ChecksumMode::Off).unwrap();
    let t2_saved = rt.block_on(async {
        let mut pasted = service
            .paste(&format!("{base}/tier2-old.bin"), &downloads, 2)
            .await
            .unwrap();
        let id = pasted.remove(0).unwrap().id;
        assert!(matches!(
            wait_saved_and_expire(&mut events, id, CUTOFF, &tier2_expire_gate, "tier2-expire")
                .await,
            Status::Failed(_)
        ));
        let saved = match service.inspect(id).await.unwrap().unwrap() {
            Some(Saved::File(s)) => s.bytes,
            other => panic!("tier2 应已有落盘进度：{other:?}"),
        };
        assert_eq!(
            saved, CUTOFF,
            "tier2 首次应完整落盘前 {CUTOFF} B，实测 {saved}"
        );
        let ranges = read_saved_ranges(service.task(id).unwrap().work_dir.as_deref().unwrap());
        *tier2_saved_ranges.lock().unwrap() = ranges;
        tier2_old_expired.store(true, Ordering::Relaxed);
        service
            .set_expected_checksum(id, Some(expected_sha256.clone()))
            .unwrap();
        let out = service
            .replace_source(id, ReplaceInput::Pasted(format!("{base}/tier2-fresh.bin")))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(out, ReplaceOutcome::Resumed(_)));
        let mut saw_weak = false;
        let ended = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match events.recv().await.expect("事件通道不应关闭") {
                    Event::WeakResumeVerified { id: wid } if wid == id => saw_weak = true,
                    Event::Ended {
                        id: eid, status, ..
                    } if eid == id => return status,
                    _ => {}
                }
            }
        })
        .await
        .expect("tier2-done 超时");
        assert_eq!(ended, Status::Done);
        assert!(
            !saw_weak,
            "带 expected_checksum 的二级换源不应触发 WeakResumeVerified"
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if service.task(id).unwrap().checksums.sha256.as_deref()
                    == Some(expected_sha256.as_str())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("带 expected_checksum 的任务在 ChecksumMode::Off 下也必须执行完成后终验");
        saved
    });
    assert!(
        tier2_recheck_bytes.load(Ordering::Relaxed) <= 512 * 1024,
        "二级换源至完成闭区间复核流量应 <= 512 KiB（无双重校验），实测 {}",
        tier2_recheck_bytes.load(Ordering::Relaxed)
    );
    let t2_stream = tier2_stream_bytes.load(Ordering::Relaxed);
    assert!(
        t2_stream <= 1536 * 1024 && t2_stream < t2_saved,
        "二级换源至完成（含 identify 首部缓冲）总重叠流式流量应 <= 1536 KiB 且低于已落盘进度 {t2_saved} B，实测 {t2_stream}"
    );
    assert_eq!(
        std::fs::read(downloads.join("tier2-old.bin")).unwrap(),
        *payload
    );

    // 3. 三级：无强 ETag 且无预设摘要 -> 拦截中段篡改 + strict_full 拦截间隙单字节篡改 + 通过时发 WeakResumeVerified
    rt.block_on(async {
        let mut pasted = service
            .paste(&format!("{base}/tier3-old.bin"), &downloads, 3)
            .await
            .unwrap();
        let id = pasted.remove(0).unwrap().id;
        assert!(matches!(
            wait_saved_and_expire(&mut events, id, CUTOFF, &tier3_expire_gate, "tier3-expire")
                .await,
            Status::Failed(_)
        ));
        let saved = match service.inspect(id).await.unwrap().unwrap() {
            Some(Saved::File(s)) => s.bytes,
            other => panic!("tier3 应已有落盘进度：{other:?}"),
        };
        assert_eq!(
            saved, CUTOFF,
            "tier3 首次应完整落盘前 {CUTOFF} B，实测 {saved}"
        );
        {
            let mut tampered = mid_tampered.lock().unwrap();
            for b in &mut tampered[64 * 1024..] {
                *b ^= 0x5A;
            }
        }
        let ranges = read_saved_ranges(service.task(id).unwrap().work_dir.as_deref().unwrap());
        *tier3_saved_ranges.lock().unwrap() = ranges;
        tier3_old_expired.store(true, Ordering::Relaxed);

        // 中段抽样点篡改 -> PrefixMismatch 且本地进度保留
        let mid_out = service
            .replace_source(
                id,
                ReplaceInput::Pasted(format!("{base}/tier3-mid-tampered.bin")),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            mid_out,
            ReplaceOutcome::Unconfirmed(ref u)
                if u.reasons == vec![MismatchItem::PrefixMismatch]
                    && u.downloaded_bytes == saved
        ));

        // 抽样窗间隙内单字节篡改，开启 strict_full 必被拦截
        let strict_out = service
            .replace_source_with_options(
                id,
                ReplaceInput::Pasted(format!("{base}/tier3-gap-tampered.bin")),
                true,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            strict_out,
            ReplaceOutcome::Unconfirmed(ref u)
                if u.reasons == vec![MismatchItem::PrefixMismatch]
                    && u.downloaded_bytes == saved
        ));

        // 换到同内容新地址 -> 通过抽样核对、发出 WeakResumeVerified、无双重校验并续传完成
        let ok_out = service
            .replace_source(id, ReplaceInput::Pasted(format!("{base}/tier3-fresh.bin")))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ok_out, ReplaceOutcome::Resumed(_)));

        let mut saw_weak = false;
        let ended = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match events.recv().await.expect("事件通道不应关闭") {
                    Event::WeakResumeVerified { id: wid } if wid == id => saw_weak = true,
                    Event::Ended {
                        id: eid, status, ..
                    } if eid == id => return status,
                    _ => {}
                }
            }
        })
        .await
        .expect("tier3-done 超时");
        assert_eq!(ended, Status::Done);
        assert!(saw_weak, "三级弱校验续传必须发出 WeakResumeVerified 事件");
    });
    assert!(
        tier3_weak_recheck_bytes.load(Ordering::Relaxed) <= 512 * 1024,
        "三级换源闭区间复核流量应 <= 512 KiB，实测 {}",
        tier3_weak_recheck_bytes.load(Ordering::Relaxed)
    );
    assert!(
        tier3_stream_bytes.load(Ordering::Relaxed) <= 2 * 1024 * 1024,
        "三级换源（含 identify 首部缓冲）总重叠流式流量应 <= 2 MiB，实测 {}",
        tier3_stream_bytes.load(Ordering::Relaxed)
    );
    assert_eq!(
        std::fs::read(downloads.join("tier3-old.bin")).unwrap(),
        *payload
    );

    service.close().unwrap();
}
