//! 显式 POST 单连接流式下载器：
//! - 仅由用户显式粘贴 POST cURL 或插件显式提交触发（浏览器自动接管绝不进入此路径）；
//! - 严禁多连接分段、严禁自动重放、不假设服务端支持 Range；
//! - 请求体与敏感请求头仅驻留内存，绝不写入 SQLite、明文日志或诊断包；
//! - 校验 2xx 响应并拒收 `text/html` 错误页，遵循任务代理与全局/单任务限速，原子 `.part` 写盘并 `rename` 至目标文件。

use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hs_m3u8_core::{FileProgress, Proxy, Stage as JobStage, Url};
use solen_relay::SpeedLimit;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{Failure, FailureKind, Finished, TaskId};

/// POST 请求体上限（16 MiB），防止恶意超长输入撑爆内存。
pub const MAX_POST_BODY_BYTES: usize = 16 * 1024 * 1024;

/// 单连接 POST 下载输出。
pub(super) struct PostOutcome {
    pub path: PathBuf,
    pub finished: Finished,
    pub renamed_from: Option<String>,
}

/// 单连接 POST 下载参数（请求体与敏感头仅驻留内存，绝不落库或写入日志）。
pub(super) struct PostRequest {
    pub task_id: TaskId,
    pub url: Url,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub folder: PathBuf,
    pub fallback_name: String,
    pub proxy: Proxy,
}

/// 执行一次单连接 POST 下载，实时经 `on_progress` 汇报进度并遵守 `global_limit` 与 `task_limit`。
pub(super) async fn run_post_download(
    request: PostRequest,
    global_limit: Arc<SpeedLimit>,
    mut task_limit_rx: watch::Receiver<Option<NonZeroU64>>,
    cancel: CancellationToken,
    mut on_progress: impl FnMut(FileProgress, u64),
) -> Result<PostOutcome, Failure> {
    let PostRequest {
        task_id,
        url,
        headers,
        body,
        folder,
        fallback_name,
        proxy,
    } = request;
    if body.len() > MAX_POST_BODY_BYTES {
        return Err(Failure::with_detail(
            FailureKind::Unrecoverable,
            crate::FailureDetail::PostBodyTooLarge {
                max_mib: MAX_POST_BODY_BYTES / (1024 * 1024),
            },
        ));
    }

    let client = build_client(&proxy)?;
    let mut req = client.post(url.as_str()).body(body);
    for (name, value) in &headers {
        req = req.header(name.as_str(), value.as_str());
    }

    let mut response = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err(Failure::with_detail(FailureKind::Other, crate::FailureDetail::Cancelled));
        }
        res = req.send() => res.map_err(|error| {
            let kind = if error.is_timeout() || error.is_connect() {
                FailureKind::Network
            } else {
                FailureKind::Other
            };
            let http = if error.is_timeout() {
                crate::HttpFailureDetail::Timeout
            } else {
                crate::HttpFailureDetail::Connect {
                    detail: crate::redact::redact_text(&error.to_string()),
                }
            };
            Failure::with_detail(
                kind,
                crate::FailureDetail::Http {
                    url: hs_m3u8_core::bare_url(&url),
                    http,
                },
            )
        })?,
    };

    let status = response.status();
    if status.is_redirection() {
        return Err(Failure::with_detail(
            FailureKind::SourceChanged,
            crate::FailureDetail::PostRedirect {
                status: status.as_u16(),
            },
        ));
    }
    if !status.is_success() {
        return Err(Failure::with_detail(
            FailureKind::Status(status.as_u16()),
            crate::FailureDetail::Http {
                url: hs_m3u8_core::bare_url(&url),
                http: crate::HttpFailureDetail::Status {
                    code: status.as_u16(),
                },
            },
        ));
    }

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_ascii_lowercase);
    if content_type
        .as_deref()
        .is_some_and(|ct| ct.starts_with("text/html") || ct.starts_with("application/xhtml+xml"))
    {
        return Err(Failure::with_detail(
            FailureKind::SourceChanged,
            crate::FailureDetail::PostGotHtml,
        ));
    }

    let total = response.content_length();
    let cd_name = response
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_disposition_filename);
    let raw_name = cd_name.unwrap_or(fallback_name);
    let safe_name = sanitize_filename(&raw_name);
    let (target_path, renamed_from) = pick_unique_path(&folder, &safe_name).map_err(|error| {
        Failure::with_detail(
            FailureKind::Disk,
            crate::FailureDetail::Io {
                path: folder.display().to_string(),
                detail: error.to_string(),
            },
        )
    })?;

    let part_path = folder.join(format!(".solen-post-{}-{safe_name}.part", task_id.0));
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
        .await
        .map_err(|error| {
            Failure::with_detail(
                FailureKind::Disk,
                crate::FailureDetail::Io {
                    path: part_path.display().to_string(),
                    detail: error.to_string(),
                },
            )
        })?;

    let task_limit = SpeedLimit::new(*task_limit_rx.borrow_and_update());
    let mut limit_open = true;
    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    let write_res: Result<(), Failure> = async {
        loop {
            let next_chunk = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(Failure::with_detail(FailureKind::Other, crate::FailureDetail::Cancelled));
                }
                changed = task_limit_rx.changed(), if limit_open => {
                    if changed.is_ok() {
                        task_limit.set(*task_limit_rx.borrow_and_update());
                    } else {
                        limit_open = false;
                    }
                    continue;
                }
                chunk = response.chunk() => chunk,
            };
            let Some(bytes) = next_chunk.map_err(|error| {
                Failure::with_detail(
                    FailureKind::Network,
                    crate::FailureDetail::Http {
                        url: hs_m3u8_core::bare_url(&url),
                        http: crate::HttpFailureDetail::Transport {
                            detail: crate::redact::redact_text(&error.to_string()),
                        },
                    },
                )
            })?
            else {
                break;
            };
            let n = bytes.len() as u64;
            if n == 0 {
                continue;
            }
            global_limit.throttle(&task_limit, n as usize).await;
            file.write_all(&bytes).await.map_err(|error| {
                Failure::with_detail(
                    FailureKind::Disk,
                    crate::FailureDetail::Io {
                        path: part_path.display().to_string(),
                        detail: error.to_string(),
                    },
                )
            })?;
            downloaded = downloaded.saturating_add(n);
            if last_emit.elapsed() >= Duration::from_millis(100) {
                last_emit = Instant::now();
                on_progress(
                    FileProgress {
                        stage: JobStage::Downloading,
                        bytes: downloaded,
                        received: downloaded,
                        total,
                        connections: 1,
                        limit: 1,
                        ..FileProgress::default()
                    },
                    n,
                );
            }
        }
        file.flush().await.map_err(|error| {
            Failure::with_detail(
                FailureKind::Disk,
                crate::FailureDetail::Io {
                    path: part_path.display().to_string(),
                    detail: error.to_string(),
                },
            )
        })?;
        Ok(())
    }
    .await;

    if let Err(err) = write_res {
        drop(file);
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(err);
    }

    drop(file);
    if let Err(error) = tokio::fs::rename(&part_path, &target_path).await {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(Failure::with_detail(
            FailureKind::Disk,
            crate::FailureDetail::Io {
                path: target_path.display().to_string(),
                detail: error.to_string(),
            },
        ));
    }

    on_progress(
        FileProgress {
            stage: JobStage::Done,
            bytes: downloaded,
            received: downloaded,
            total: total.or(Some(downloaded)),
            connections: 1,
            limit: 1,
            ..FileProgress::default()
        },
        0,
    );

    Ok(PostOutcome {
        path: target_path,
        finished: Finished {
            duration: None,
            bytes: downloaded,
            resolution: None,
            segment_bytes: false,
            media: None,
        },
        renamed_from,
    })
}

fn build_client(proxy: &Proxy) -> Result<reqwest::Client, Failure> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none());
    match proxy {
        Proxy::Direct => {
            builder = builder.no_proxy();
        }
        Proxy::System => {}
        Proxy::Url(url) => {
            let p = reqwest::Proxy::all(url.as_str()).map_err(|error| {
                Failure::with_detail(
                    FailureKind::Network,
                    crate::FailureDetail::SystemProxy {
                        detail: crate::redact::redact_text(&error.to_string()),
                    },
                )
            })?;
            builder = builder.proxy(p);
        }
    }
    builder.build().map_err(|error| {
        Failure::with_detail(
            FailureKind::Network,
            crate::FailureDetail::HttpClientInit {
                detail: crate::redact::redact_text(&error.to_string()),
            },
        )
    })
}

fn parse_content_disposition_filename(header: &str) -> Option<String> {
    for part in header.split(';').skip(1) {
        let trimmed = part.trim();
        if let Some(rest) = trimmed
            .strip_prefix("filename*=")
            .or_else(|| trimmed.strip_prefix("FILENAME*="))
        {
            let value = rest.trim().trim_matches('"');
            if let Some((_, encoded)) = value.rsplit_once("''")
                && let Ok(decoded) = percent_encoding::percent_decode_str(encoded).decode_utf8()
                && !decoded.trim().is_empty()
            {
                return Some(decoded.into_owned());
            }
        }
        if let Some(rest) = trimmed
            .strip_prefix("filename=")
            .or_else(|| trimmed.strip_prefix("FILENAME="))
        {
            let value = rest.trim().trim_matches('"');
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn sanitize_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download.bin");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "download.bin".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn pick_unique_path(folder: &Path, name: &str) -> std::io::Result<(PathBuf, Option<String>)> {
    std::fs::create_dir_all(folder)?;
    let candidate = folder.join(name);
    if !candidate.exists() {
        return Ok((candidate, None));
    }
    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let ext = Path::new(name).extension().and_then(|s| s.to_str());
    for n in 2..=9999 {
        let next_name = match ext {
            Some(ext) => format!("{stem} {n}.{ext}"),
            None => format!("{stem} {n}"),
        };
        let next_path = folder.join(&next_name);
        if !next_path.exists() {
            return Ok((next_path, Some(name.to_owned())));
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "同名文件过多",
    ))
}
