//! 本地文件安全打开、文件下载防 HTML 伪装预检、首段 Range 字节级比对与任务目录换源原子改写。

use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use hs_m3u8_core::{
    CancellationToken, Engine, Error as CoreError, FileInfo, FileOutput, FileOutputOptions,
    FileProgress, FileRequest, HttpErrorKind, Job, Resource, Source, Url,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

/// 换源核对本地已有进度时的首段字节比对窗口上限（64 KiB）。
pub const VERIFY_WINDOW_BYTES: u64 = 64 * 1024;

/// 嗅探无明确 MIME 的小响应是否为 HTML 错误页/登录页的读取上限（64 KiB）。
const HTML_SNIFF_FETCH_LIMIT: u64 = 64 * 1024;

/// 嗅探 HTML 文档头部的最大前缀字节数。
const HTML_SNIFF_HEAD_BYTES: usize = 512;

/// 服务器对默认 `Accept` 返回 `406 Not Acceptable` 时回退使用的网页导航 `Accept` 请求头（与核心 `navigating()` 一致）。
pub(crate) const NAVIGATING_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7";

static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(1);

/// 不跟随符号链接，打开 FIFO 时不等待写入者。读取前须用句柄的元数据确认是普通文件。
pub(crate) fn open_no_follow(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // O_NOFOLLOW 拒绝打开符号链接；O_NONBLOCK 防止打开命名管道时阻塞线程。
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_FLAG_OPEN_REPARSE_POINT：打开重解析点本身而不跟随目标，后续 `file.metadata().file_type().is_file()` 会将其拒掉。
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    opts.open(path)
}

/// 响应 `Content-Type` 是否声明为 HTML / XHTML 文档。
pub(crate) fn is_html_mime(content_type: &str) -> bool {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(essence.as_str(), "text/html" | "application/xhtml+xml")
}

/// `Content-Type` 是否缺失或为可能包裹 HTML 错误页的泛化类型。
pub(crate) fn is_ambiguous_mime(content_type: Option<&str>) -> bool {
    let Some(raw) = content_type else {
        return true;
    };
    let essence = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        essence.as_str(),
        "" | "application/octet-stream" | "binary/octet-stream" | "text/plain"
    )
}

/// 目标文件本身是否预期就是 HTML 文档（按新建时认出的 `Content-Type` 或目标文件扩展名判断）。
pub(crate) fn is_html_expected(path: &Path, expected_content_type: Option<&str>) -> bool {
    if expected_content_type.is_some_and(is_html_mime) {
        return true;
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "html" | "htm" | "xhtml"))
}

/// 嗅探响应首部字节是否为 HTML / XHTML 文档（忽略 UTF-8 BOM 与前导 ASCII 空白）。
pub(crate) fn looks_like_html_bytes(bytes: &[u8]) -> bool {
    let stripped = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let trimmed = stripped
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |idx| &stripped[idx..]);
    if trimmed.is_empty() {
        return false;
    }
    let head = &trimmed[..trimmed.len().min(HTML_SNIFF_HEAD_BYTES)];
    let lower: Vec<u8> = head.iter().map(u8::to_ascii_lowercase).collect();
    if lower.starts_with(b"<!doctype html") || lower.starts_with(b"<html") {
        return true;
    }
    if (lower.starts_with(b"<?xml") || lower.starts_with(b"<!--"))
        && (contains_subslice(&lower, b"<html") || contains_subslice(&lower, b"<!doctype html"))
    {
        return true;
    }
    false
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// 提取强 ETag（弱验证器 `W/` 不能用于字节范围等价性核对）。
pub(crate) fn strong_etag(etag: Option<&str>) -> Option<&str> {
    let trimmed = etag?.trim();
    if trimmed.is_empty() || trimmed.starts_with("W/") || trimmed.starts_with("w/") {
        None
    } else {
        Some(trimmed)
    }
}

/// 计算字符串的小写十六进制 SHA-256（与 `hs-m3u8-core` `job.json` 的 `url_digest` 算法一致）。
pub(crate) fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// 本地文件任务目录（`<work_dir>`）中的已落盘状态快照。
#[derive(Debug, Clone, Default)]
pub(crate) struct LocalFileState {
    pub has_record: bool,
    pub recorded_length: Option<u64>,
    pub recorded_etag: Option<String>,
    pub recorded_last_modified: Option<String>,
    pub downloaded_bytes: u64,
    /// 第一个已落盘范围的起点与前 `min(段长, 64 KiB)` 字节，供换源时与新地址发起首段 Range 逐字节比对。
    pub first_slice: Option<(u64, Vec<u8>)>,
}

/// 读取文件任务目录中的 `job.json`、`ranges.json` 与首个已落盘段字节。目录或记录尚未创建时返回默认空状态；
/// 记录存在但格式损坏或读取失败时如实返回错误。
pub(crate) fn read_local_file_state(work_dir: &Path) -> Result<LocalFileState, String> {
    let job_path = work_dir.join("job.json");
    if !job_path
        .try_exists()
        .map_err(|e| format!("检查 {} 失败：{e}", job_path.display()))?
    {
        return Ok(LocalFileState::default());
    }
    let job_bytes =
        fs::read(&job_path).map_err(|e| format!("读取 {} 失败：{e}", job_path.display()))?;
    let job_val: Value = serde_json::from_slice(&job_bytes)
        .map_err(|e| format!("解析 {} 失败：{e}", job_path.display()))?;
    if job_val.get("kind").and_then(Value::as_str) != Some("file") {
        return Err(format!("{} 不是文件任务目录", work_dir.display()));
    }
    let recorded_length = match job_val.get("length") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| format!("{} 中的 length 非法", job_path.display()))?,
        ),
    };
    let recorded_etag = job_val
        .get("etag")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let recorded_last_modified = job_val
        .get("last_modified")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let ranges_path = work_dir.join("ranges.json");
    let mut downloaded_bytes = 0u64;
    let mut first_range: Option<(u64, u64)> = None;
    if ranges_path
        .try_exists()
        .map_err(|e| format!("检查 {} 失败：{e}", ranges_path.display()))?
    {
        let ranges_bytes = fs::read(&ranges_path)
            .map_err(|e| format!("读取 {} 失败：{e}", ranges_path.display()))?;
        let ranges_val: Value = serde_json::from_slice(&ranges_bytes)
            .map_err(|e| format!("解析 {} 失败：{e}", ranges_path.display()))?;
        let arr = ranges_val
            .get("ranges")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{} 缺少 ranges 数组", ranges_path.display()))?;
        for item in arr {
            let pair = item
                .as_array()
                .filter(|a| a.len() == 2)
                .ok_or_else(|| format!("{} 范围项格式错误", ranges_path.display()))?;
            let start = pair[0]
                .as_u64()
                .ok_or_else(|| format!("{} 范围起点无效", ranges_path.display()))?;
            let end = pair[1]
                .as_u64()
                .ok_or_else(|| format!("{} 范围终点无效", ranges_path.display()))?;
            if end <= start {
                return Err(format!("{} 含空或倒置范围", ranges_path.display()));
            }
            downloaded_bytes = downloaded_bytes.saturating_add(end - start);
            if first_range.is_none() {
                first_range = Some((start, end));
            }
        }
    }

    let first_slice = match first_range {
        Some((start, end)) => {
            let data_path = work_dir.join("data");
            let mut file = open_no_follow(&data_path)
                .map_err(|e| format!("打开 {} 失败：{e}", data_path.display()))?;
            let meta = file
                .metadata()
                .map_err(|e| format!("读取 {} 元数据失败：{e}", data_path.display()))?;
            if !meta.file_type().is_file() {
                return Err(format!("{} 不是普通文件", data_path.display()));
            }
            let take = (end - start).min(VERIFY_WINDOW_BYTES) as usize;
            if meta.len() < start.saturating_add(take as u64) {
                return Err(format!("{} 长度短于已记录的范围", data_path.display()));
            }
            file.seek(SeekFrom::Start(start))
                .map_err(|e| format!("定位 {} 失败：{e}", data_path.display()))?;
            let mut buf = vec![0u8; take];
            file.read_exact(&mut buf)
                .map_err(|e| format!("读取 {} 已下载首段失败：{e}", data_path.display()))?;
            Some((start, buf))
        }
        None => None,
    };

    Ok(LocalFileState {
        has_record: true,
        recorded_length,
        recorded_etag,
        recorded_last_modified,
        downloaded_bytes,
        first_slice,
    })
}

/// 在已通过多重身份核对后，原子更新文件任务目录 `job.json` 中的 `url_digest` 与新地址验证器，保留既有已下数据与范围；
/// 返回改写前的原始 `job.json` 字节以便在锁交接阶段若任务刚被取消时无损回滚。
pub(crate) fn rewrite_file_workdir_source(
    work_dir: &Path,
    new_url: &Url,
    new_etag: Option<&str>,
    new_last_modified: Option<&str>,
) -> Result<Option<Vec<u8>>, String> {
    let job_path = work_dir.join("job.json");
    if !job_path
        .try_exists()
        .map_err(|e| format!("检查 {} 失败：{e}", job_path.display()))?
    {
        return Ok(None);
    }
    let job_bytes =
        fs::read(&job_path).map_err(|e| format!("读取 {} 失败：{e}", job_path.display()))?;
    let mut job_val: Value = serde_json::from_slice(&job_bytes)
        .map_err(|e| format!("解析 {} 失败：{e}", job_path.display()))?;
    let obj = job_val
        .as_object_mut()
        .ok_or_else(|| format!("{} 不是 JSON 对象", job_path.display()))?;
    if obj.get("kind").and_then(Value::as_str) != Some("file") {
        return Err(format!("{} 不是文件任务记录", job_path.display()));
    }
    obj.insert(
        "url_digest".to_owned(),
        Value::String(sha256_hex(new_url.as_str())),
    );
    obj.insert(
        "etag".to_owned(),
        match strong_etag(new_etag) {
            Some(etag) => Value::String(etag.to_owned()),
            None => Value::Null,
        },
    );
    obj.insert(
        "last_modified".to_owned(),
        match new_last_modified.map(str::trim).filter(|s| !s.is_empty()) {
            Some(lm) => Value::String(lm.to_owned()),
            None => Value::Null,
        },
    );
    let serialized = serde_json::to_vec(&job_val)
        .map_err(|e| format!("序列化 {} 失败：{e}", job_path.display()))?;
    write_job_json_atomic(work_dir, &serialized)?;
    Ok(Some(job_bytes))
}

/// 将 `job.json` 原子恢复为换源改写前的原始字节。
pub(crate) fn restore_file_workdir_job(work_dir: &Path, prev_bytes: &[u8]) -> Result<(), String> {
    write_job_json_atomic(work_dir, prev_bytes)
}

fn write_job_json_atomic(work_dir: &Path, bytes: &[u8]) -> Result<(), String> {
    let job_path = work_dir.join("job.json");
    let pid = std::process::id();
    let seq = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
    let part_path = work_dir.join(format!("job.json.part.{pid}.{seq}"));
    {
        let mut part = File::create(&part_path)
            .map_err(|e| format!("创建 {} 失败：{e}", part_path.display()))?;
        part.write_all(bytes)
            .map_err(|e| format!("写入 {} 失败：{e}", part_path.display()))?;
        part.sync_all()
            .map_err(|e| format!("同步 {} 失败：{e}", part_path.display()))?;
    }
    fs::rename(&part_path, &job_path).map_err(|e| {
        let _ = fs::remove_file(&part_path);
        format!("原子替换 {} 失败：{e}", job_path.display())
    })
}

/// 对缺失或泛化 MIME 的小响应（`<= 64 KiB` 或未知长度）执行纯内存首部嗅探，拦截未声明 `text/html` 的 HTML 登录页/错误页；
/// 对已知大于 `64 KiB` 的文件不创建任何临时目录、不发额外请求。
pub(crate) async fn sniff_ambiguous_html(
    engine: &Engine,
    source: &Source,
    info: &FileInfo,
    cancel: &CancellationToken,
) -> Result<bool, CoreError> {
    if !info.length.is_none_or(|l| l <= HTML_SNIFF_FETCH_LIMIT) {
        return Ok(false);
    }
    match fetch_with_406_fallback(engine, source, HTML_SNIFF_FETCH_LIMIT, cancel).await {
        Ok(body) => Ok(looks_like_html_bytes(&body)),
        Err(CoreError::ResponseTooLarge { .. }) => Ok(false),
        Err(err) => Err(err),
    }
}

async fn fetch_with_406_fallback(
    engine: &Engine,
    source: &Source,
    limit: u64,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, CoreError> {
    let can_retry_406 = !has_accept_header(&source.http.headers);
    let first = cancel
        .run_until_cancelled(engine.fetch(source, limit))
        .await
        .ok_or(CoreError::Cancelled)?;
    match first {
        Ok(resp) => Ok(resp.body),
        Err(CoreError::Http {
            kind: HttpErrorKind::Status(406),
            ..
        }) if can_retry_406 => {
            let mut nav = source.clone();
            let url = nav.url.clone();
            add_navigating_headers(&url, &mut nav.http.headers);
            let second = cancel
                .run_until_cancelled(engine.fetch(&nav, limit))
                .await
                .ok_or(CoreError::Cancelled)?;
            second.map(|resp| resp.body)
        }
        Err(other) => Err(other),
    }
}

#[cfg(windows)]
fn mark_windows_sparse_file(path: &Path) -> bool {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("fsutil")
        .arg("sparse")
        .arg("setflag")
        .arg(path)
        .arg("1")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .is_ok_and(|out| out.status.success())
}

struct ScratchCleanup(PathBuf);

impl Drop for ScratchCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 经 `hs_m3u8_core::Engine` 向支持 `Range` 的远端文件发起单段 `[start, start + len)` 请求并读回精确字节（不触碰任何原任务目录）。
pub(crate) async fn fetch_remote_range_slice(
    engine: &Engine,
    source: &Source,
    info: &FileInfo,
    total_len: u64,
    (start, len): (u64, usize),
    scratch_root: &Path,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, CoreError> {
    let Some(end) = start
        .checked_add(len as u64)
        .filter(|&end| len > 0 && end <= total_len)
    else {
        return Err(CoreError::InvalidInput(format!(
            "首段校验范围无效：start={start}, len={len}, total={total_len}"
        )));
    };

    if total_len <= HTML_SNIFF_FETCH_LIMIT {
        let body = fetch_with_406_fallback(engine, source, total_len, cancel).await?;
        let end_idx = end as usize;
        let start_idx = start as usize;
        if body.len() < end_idx {
            return Err(CoreError::InvalidInput(format!(
                "远端文件实际字节数（{}）短于声明长度（{total_len}）",
                body.len()
            )));
        }
        return Ok(body[start_idx..end_idx].to_vec());
    }

    let seq = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir_name = format!("solen-range-verify-{pid}-{seq}");

    let mut remaining_ranges = Vec::new();
    if start > 0 {
        remaining_ranges.push(json!([0, start]));
    }
    if end < total_len {
        remaining_ranges.push(json!([end, total_len]));
    }
    let job_json = json!({
        "kind": "file",
        "format_version": 18,
        "url_digest": sha256_hex(source.url.as_str()),
        "length": total_len,
        "etag": strong_etag(info.etag.as_deref()),
        "last_modified": info.last_modified,
        "identity_digest": Value::Null,
    });
    let ranges_json = json!({
        "format_version": 18,
        "ranges": remaining_ranges,
    });

    let preferred_root = scratch_root.to_path_buf();
    let scratch_dir = tokio::task::spawn_blocking(move || -> std::io::Result<PathBuf> {
        let init_at = |base: &Path| -> std::io::Result<(PathBuf, bool)> {
            let dir = base.join(&dir_name);
            let work = dir.join("probe.hsdl");
            fs::create_dir_all(&work)?;
            fs::write(
                work.join("job.json"),
                serde_json::to_vec(&job_json).expect("固定结构 JSON 序列化不会失败"),
            )?;
            fs::write(
                work.join("ranges.json"),
                serde_json::to_vec(&ranges_json).expect("固定结构 JSON 序列化不会失败"),
            )?;
            let data_path = work.join("data");
            #[cfg(windows)]
            {
                const NON_SPARSE_SAFE_CAP: u64 = 64 * 1024 * 1024;
                drop(File::create(&data_path)?);
                let sparse = mark_windows_sparse_file(&data_path);
                if !sparse && total_len > NON_SPARSE_SAFE_CAP {
                    let _ = fs::remove_dir_all(&dir);
                    return Ok((dir, false));
                }
                let data_file = OpenOptions::new().write(true).open(&data_path)?;
                data_file.set_len(total_len)?;
                Ok((dir, true))
            }
            #[cfg(not(windows))]
            {
                let data_file = File::create(&data_path)?;
                data_file.set_len(total_len)?;
                Ok((dir, true))
            }
        };

        let (dir, ok) = init_at(&preferred_root)?;
        if ok {
            return Ok(dir);
        }
        let sys_temp = std::env::temp_dir();
        if sys_temp != preferred_root {
            let (fallback_dir, fallback_ok) = init_at(&sys_temp)?;
            if fallback_ok {
                return Ok(fallback_dir);
            }
        }
        Err(std::io::Error::other(
            "临时校验目录所在文件系统不支持稀疏大文件，已跳过物理预分配",
        ))
    })
    .await
    .expect("初始化临时校验目录不会 panic")
    .map_err(|e| CoreError::InvalidInput(format!("准备首段校验临时目录失败：{e}")))?;

    let cleanup = ScratchCleanup(scratch_dir.clone());
    let probe_work = scratch_dir.join("probe.hsdl");
    let probe_out = scratch_dir.join("probe.bin");

    let mut output = FileOutputOptions::new(probe_out.clone());
    output.work_dir = Some(probe_work);
    output.overwrite = true;
    let mut req = FileRequest::new(source.clone(), output);
    req.connections = NonZeroUsize::new(1).unwrap();
    req.chunk_size = NonZeroU64::new(len as u64);

    let result = run_file_job_with_406_fallback(engine, req, cancel).await?;
    let _ = result;

    let slice = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        let mut f = open_no_follow(&probe_out)?;
        f.seek(SeekFrom::Start(start))?;
        let mut buf = vec![0u8; len];
        f.read_exact(&mut buf)?;
        Ok(buf)
    })
    .await
    .expect("读取临时校验切片不会 panic")
    .map_err(|e| CoreError::InvalidInput(format!("读取首段校验数据失败：{e}")))?;

    drop(cleanup);
    Ok(slice)
}

pub(crate) fn has_accept_header(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("accept"))
}

pub(crate) fn has_user_agent_header(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
}

fn has_header(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name))
}

/// 按核心库 `navigating()` 的规则补齐网页导航请求头（不覆盖调用方已显式提供的同名头与 User-Agent）。
pub(crate) fn add_navigating_headers(url: &Url, headers: &mut Vec<(String, String)>) {
    if has_header(headers, "user-agent") {
        return;
    }
    if !has_header(headers, "upgrade-insecure-requests") {
        headers.push(("Upgrade-Insecure-Requests".to_owned(), "1".to_owned()));
    }
    if !has_header(headers, "accept") {
        headers.push(("Accept".to_owned(), NAVIGATING_ACCEPT.to_owned()));
    }
    let has_sec_fetch = headers.iter().any(|(n, _)| {
        n.get(..10)
            .is_some_and(|p| p.eq_ignore_ascii_case("sec-fetch-"))
    });
    if url.scheme() == "https" && !has_header(headers, "referer") && !has_sec_fetch {
        headers.extend([
            ("Sec-Fetch-Site".to_owned(), "none".to_owned()),
            ("Sec-Fetch-Mode".to_owned(), "navigate".to_owned()),
            ("Sec-Fetch-User".to_owned(), "?1".to_owned()),
            ("Sec-Fetch-Dest".to_owned(), "document".to_owned()),
        ]);
    }
}

pub(crate) async fn run_file_job_with_406_fallback(
    engine: &Engine,
    mut request: FileRequest,
    cancel: &CancellationToken,
) -> Result<FileOutput, CoreError> {
    let can_retry_406 = !has_accept_header(&request.source.http.headers);
    match run_single_file_job(engine, request.clone(), cancel).await {
        Err(CoreError::Http {
            kind: HttpErrorKind::Status(406),
            ..
        }) if can_retry_406 => {
            let url = request.source.url.clone();
            add_navigating_headers(&url, &mut request.source.http.headers);
            run_single_file_job(engine, request, cancel).await
        }
        other => other,
    }
}

async fn run_single_file_job(
    engine: &Engine,
    request: FileRequest,
    cancel: &CancellationToken,
) -> Result<FileOutput, CoreError> {
    let job = engine.start_file(request)?;
    let control = job.control();
    let waiting = job.wait();
    tokio::pin!(waiting);
    tokio::select! {
        res = &mut waiting => res,
        () = cancel.cancelled() => {
            control.cancel();
            waiting.await
        }
    }
}

/// 在文件下载或续传正式启动前执行防 HTML 登录页/错误页伪装预检（同时支持 `406` 网页导航请求头自动回退）。
/// 若检测到上游已变成 HTML 页面、不再支持断点续传或与已知长度不符，立即返回 `CoreError::NotExpected` 而不触碰原任务目录或输出文件。
pub(crate) async fn preflight_and_start_file(
    engine: &Engine,
    mut request: FileRequest,
    work_dir: &Path,
    expect_non_html: bool,
    cancel: &CancellationToken,
) -> Result<Job<FileOutput, FileProgress>, CoreError> {
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    let work_dir_buf = work_dir.to_path_buf();
    let local = tokio::task::spawn_blocking(move || read_local_file_state(&work_dir_buf))
        .await
        .expect("读取任务目录状态不会 panic")
        .map_err(CoreError::InvalidInput)?;

    let known_len = local
        .recorded_length
        .or_else(|| request.expected.as_ref().and_then(|e| e.length));

    // 先测试不带导航头的直接请求以识别是否需要 406 导航 Accept 头，同时校验响应类型与长度
    let identified = identify_detecting_406(engine, &mut request.source, cancel).await?;
    let not_expected = || CoreError::NotExpected {
        url: Box::new(request.source.url.clone()),
    };

    match identified {
        Resource::Page { .. } if expect_non_html => return Err(not_expected()),
        Resource::Page { .. } => {}
        Resource::Playlist(_) => return Err(not_expected()),
        Resource::File(info) => {
            if expect_non_html && info.content_type.as_deref().is_some_and(is_html_mime) {
                return Err(not_expected());
            }
            if local.downloaded_bytes > 0 && !info.accepts_ranges {
                return Err(not_expected());
            }
            if let Some(expected_len) = known_len
                && info.length != Some(expected_len)
            {
                return Err(not_expected());
            }
            // 对缺失或泛化 MIME 的小响应执行纯内存首部嗅探，拦截未声明 text/html 的 HTML 登录页/错误页
            if expect_non_html
                && is_ambiguous_mime(info.content_type.as_deref())
                && sniff_ambiguous_html(engine, &request.source, &info, cancel).await?
            {
                return Err(not_expected());
            }
        }
    }

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    engine.start_file(request)
}

/// 探测来源并识别是否需要补上 406 网页导航 `Accept` 头：若普通请求返回 406 而导航头成功，则将导航头保留到 `source.http.headers`。
pub(crate) async fn identify_detecting_406(
    engine: &Engine,
    source: &mut Source,
    cancel: &CancellationToken,
) -> Result<Resource, CoreError> {
    if !has_accept_header(&source.http.headers) && !has_user_agent_header(&source.http.headers) {
        // 用带显式 `Accept: */*` 的副本探测一次，确认服务器是否对非浏览器导航 Accept 返回 406
        let mut raw_probe = source.clone();
        raw_probe
            .http
            .headers
            .push(("Accept".to_owned(), "*/*".to_owned()));
        let first = cancel
            .run_until_cancelled(engine.identify(&raw_probe))
            .await
            .ok_or(CoreError::Cancelled)?;
        match first {
            Ok(resource) => return Ok(resource),
            Err(CoreError::Http {
                kind: HttpErrorKind::Status(406),
                ..
            }) => {
                let url = source.url.clone();
                add_navigating_headers(&url, &mut source.http.headers);
            }
            Err(other) => return Err(other),
        }
    }
    cancel
        .run_until_cancelled(engine.identify(source))
        .await
        .ok_or(CoreError::Cancelled)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_detection_covers_mime_and_body_signatures() {
        assert!(is_html_mime("text/html; charset=utf-8"));
        assert!(is_html_mime("Application/XHTML+XML"));
        assert!(!is_html_mime("application/zip"));

        assert!(is_html_expected(Path::new("/tmp/page.html"), None));
        assert!(is_html_expected(
            Path::new("/tmp/page.bin"),
            Some("text/html; charset=utf-8")
        ));
        assert!(!is_html_expected(
            Path::new("/tmp/archive.zip"),
            Some("application/zip")
        ));

        assert!(looks_like_html_bytes(
            b"  \n<!DOCTYPE html><html><body>Login</body></html>"
        ));
        assert!(looks_like_html_bytes(b"\xEF\xBB\xBF<HTML lang=\"en\">"));
        assert!(looks_like_html_bytes(
            b"<?xml version=\"1.0\"?>\n<html xmlns=\"http://www.w3.org/1999/xhtml\">"
        ));
        assert!(!looks_like_html_bytes(b"PK\x03\x04\x14\x00\x00\x00"));
        assert!(!looks_like_html_bytes(b"\x00\x00\x00\x18ftypmp42"));
    }

    #[test]
    fn strong_etag_rejects_weak_validators() {
        assert_eq!(strong_etag(Some("\"abc123\"")), Some("\"abc123\""));
        assert_eq!(strong_etag(Some("W/\"abc123\"")), None);
        assert_eq!(strong_etag(Some("w/\"abc123\"")), None);
        assert_eq!(strong_etag(Some("   ")), None);
        assert_eq!(strong_etag(None), None);
    }

    #[test]
    fn read_and_rewrite_local_workdir_preserves_ranges_and_updates_digest() {
        let dir = std::env::temp_dir().join(format!(
            "solen-file-test-{}-{}",
            std::process::id(),
            SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let old_url = Url::parse("https://cdn1.example.test/pack.zip?sig=old").unwrap();
        let new_url = Url::parse("https://cdn2.example.test/pack.zip?sig=new").unwrap();

        fs::write(
            dir.join("job.json"),
            serde_json::to_vec(&json!({
                "kind": "file",
                "format_version": 18,
                "url_digest": sha256_hex(old_url.as_str()),
                "length": 100_000u64,
                "etag": "\"v1\"",
                "last_modified": "Wed, 01 Apr 2026 00:00:00 GMT",
                "identity_digest": null,
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            dir.join("ranges.json"),
            serde_json::to_vec(&json!({
                "format_version": 18,
                "ranges": [[0u64, 4096u64], [8192u64, 12288u64]],
            }))
            .unwrap(),
        )
        .unwrap();
        let mut payload = vec![0u8; 100_000];
        for (i, b) in payload[..4096].iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        fs::write(dir.join("data"), &payload).unwrap();

        let state = read_local_file_state(&dir).unwrap();
        assert!(state.has_record);
        assert_eq!(state.recorded_length, Some(100_000));
        assert_eq!(state.downloaded_bytes, 8192);
        let (start, slice) = state.first_slice.unwrap();
        assert_eq!(start, 0);
        assert_eq!(slice, &payload[..4096]);

        let prev = rewrite_file_workdir_source(
            &dir,
            &new_url,
            Some("W/\"weak\""),
            Some("Thu, 02 Apr 2026 00:00:00 GMT"),
        )
        .unwrap()
        .expect("已有 job.json 时应返回改写前的备份");
        let updated: Value =
            serde_json::from_slice(&fs::read(dir.join("job.json")).unwrap()).unwrap();
        assert_eq!(
            updated["url_digest"].as_str(),
            Some(sha256_hex(new_url.as_str()).as_str())
        );
        assert!(updated["etag"].is_null());
        assert_eq!(
            updated["last_modified"].as_str(),
            Some("Thu, 02 Apr 2026 00:00:00 GMT")
        );
        assert_eq!(updated["length"].as_u64(), Some(100_000));

        restore_file_workdir_job(&dir, &prev).unwrap();
        let restored: Value =
            serde_json::from_slice(&fs::read(dir.join("job.json")).unwrap()).unwrap();
        assert_eq!(
            restored["url_digest"].as_str(),
            Some(sha256_hex(old_url.as_str()).as_str())
        );
        assert_eq!(restored["etag"].as_str(), Some("\"v1\""));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fetch_remote_range_slice_rejects_invalid_bounds_without_panicking() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let engine = Engine::new(NonZeroUsize::new(2).unwrap());
            let url = Url::parse("http://127.0.0.1:9/test.bin").unwrap();
            let source = Source::new(url.clone());
            let info = FileInfo {
                url,
                length: Some(1024),
                accepts_ranges: true,
                etag: None,
                last_modified: None,
                content_type: None,
                file_name: None,
            };
            let cancel = CancellationToken::new();
            let zero_err = fetch_remote_range_slice(
                &engine,
                &source,
                &info,
                1024,
                (0, 0),
                &std::env::temp_dir(),
                &cancel,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(zero_err, CoreError::InvalidInput(_)),
                "{zero_err:?}"
            );

            let oob_err = fetch_remote_range_slice(
                &engine,
                &source,
                &info,
                1024,
                (1000, 64),
                &std::env::temp_dir(),
                &cancel,
            )
            .await
            .unwrap_err();
            assert!(matches!(oob_err, CoreError::InvalidInput(_)), "{oob_err:?}");
        });
    }
}
