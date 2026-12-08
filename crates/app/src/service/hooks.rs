//! HLS 网页视频格式的站点回调桥接（设计文档 7.5）：
//! - `on_request`：将格式上的 `segment_query` 与 `key_query` 追加到分片/init 段与密钥请求地址上，纯内存就地完成，不启动插件进程。
//! - `on_key`：将密钥接口原始字节交给插件的 `key` 操作换算为 16 字节 AES 密钥。
//! - `on_init` / `on_segment`：将分片写入任务目录下的专属临时子目录，交给插件的 `segment` 操作处理后读回并立即删除临时文件。

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hs_m3u8_core::{
    CancellationToken, Error as CoreError, HookError, HookKind as CoreHookKind, Hooks, Purpose,
    RequestParts, Url,
};
use solen_plugin::{
    Format, HookKind as PluginHookKind, HookSession, KeyRequest, PluginError, Runner,
    SegmentRequest,
};

/// 插件写出分片输出文件的硬上限（512 MiB），防止恶意或异常插件写出超大文件耗尽内存。
const MAX_SEGMENT_OUTPUT: u64 = 512 << 20;
/// 正常分片输出上限的下界（256 MiB）：允许去壳/重封后略大于原始输入。
const MIN_SEGMENT_OUTPUT_CAP: u64 = 256 << 20;

/// 放入 [`hs_m3u8_core::Error::Hook`] 中的插件错误包装，便于业务层按原始 [`PluginError`] 精确分类与处理取消。
#[derive(Debug)]
pub(crate) struct PluginHookError(pub PluginError);

impl fmt::Display for PluginHookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for PluginHookError {}

/// 从核心错误中递归提取内嵌的 [`PluginError`]（穿透 `Segment`、`Key`、`Cleanup`、`Hook`）。
pub(crate) fn plugin_hook_error(error: &CoreError) -> Option<&PluginError> {
    match error {
        CoreError::Hook { cause, .. } => cause.downcast_ref::<PluginHookError>().map(|e| &e.0),
        CoreError::Segment { cause, .. } | CoreError::Key { cause, .. } => plugin_hook_error(cause),
        CoreError::Cleanup { failure, .. } => plugin_hook_error(failure),
        _ => None,
    }
}

/// 一次网页视频 HLS 下载所需的回调与资源句柄；下载结束后须调用 [`HlsHookGuard::close`] 停止回调子进程并清理临时目录。
pub(super) struct HlsHookGuard {
    pub hooks: Arc<dyn Hooks>,
    cancel: CancellationToken,
    session: Option<Arc<HookSession>>,
    hook_dir: Option<PathBuf>,
}

impl HlsHookGuard {
    /// 按 `format` 的 `hooks`、`segment_query`、`key_query` 组装核心 [`Hooks`]；若该格式无需任何回调与附加参数则返回 `Ok(None)`。
    pub(super) async fn build(
        page_url: &Url,
        format: &Format,
        runner: &Arc<Runner>,
        work_dir: &Path,
        role: &str,
        runtime: tokio::runtime::Handle,
        parent_cancel: &CancellationToken,
    ) -> Result<Option<Self>, PluginError> {
        let segment_query = format
            .segment_query
            .as_deref()
            .map(clean_query)
            .transpose()?
            .flatten();
        let key_query = format
            .key_query
            .as_deref()
            .map(clean_query)
            .transpose()?
            .flatten();
        let has_key = format.hooks.contains(&PluginHookKind::Key);
        let has_segment = format.hooks.contains(&PluginHookKind::Segment);

        if !has_key && !has_segment && segment_query.is_none() && key_query.is_none() {
            return Ok(None);
        }

        let hook_dir = if has_segment {
            let dir = work_dir.join(format!("hooks-{role}"));
            tokio::fs::create_dir_all(&dir).await.map_err(|error| {
                PluginError::Disk(format!(
                    "创建分片回调临时目录 {} 失败：{error}",
                    dir.display()
                ))
            })?;
            Some(dir)
        } else {
            None
        };

        let session = if has_key || has_segment {
            Some(Arc::new(runner.hook_session(hook_dir.as_deref())))
        } else {
            None
        };

        let cancel = parent_cancel.child_token();
        let hooks = Arc::new(HlsHooks {
            page_url: page_url.clone(),
            segment_query,
            key_query,
            has_key,
            has_segment,
            session: session.clone(),
            hook_dir: hook_dir.clone(),
            runtime,
            cancel: cancel.clone(),
            seq: AtomicU64::new(0),
        });

        Ok(Some(HlsHookGuard {
            hooks,
            cancel,
            session,
            hook_dir,
        }))
    }

    /// 取消并等待在途回调退出、关闭子进程，并清理任务目录中的分片回调临时子目录。
    pub(super) async fn close(self) {
        self.cancel.cancel();
        if let Some(session) = self.session {
            session.close().await;
        }
        if let Some(dir) = self.hook_dir {
            let _cleaned = tokio::fs::remove_dir_all(&dir).await;
        }
    }
}

struct HlsHooks {
    page_url: Url,
    segment_query: Option<String>,
    key_query: Option<String>,
    has_key: bool,
    has_segment: bool,
    session: Option<Arc<HookSession>>,
    hook_dir: Option<PathBuf>,
    runtime: tokio::runtime::Handle,
    cancel: CancellationToken,
    seq: AtomicU64,
}

impl Hooks for HlsHooks {
    fn implements(&self, hook: CoreHookKind) -> bool {
        match hook {
            CoreHookKind::Request | CoreHookKind::Playlist => false,
            CoreHookKind::Key => self.has_key,
            CoreHookKind::Init | CoreHookKind::Segment => self.has_segment,
        }
    }

    fn on_request(&self, purpose: Purpose, request: &mut RequestParts) -> Result<(), HookError> {
        let extra = match purpose {
            Purpose::Segment | Purpose::Init => self.segment_query.as_deref(),
            Purpose::Key => self.key_query.as_deref(),
            Purpose::Playlist | Purpose::File | Purpose::Call => None,
        };
        if let Some(extra) = extra {
            append_query(&mut request.url, extra);
        }
        Ok(())
    }

    fn on_key(&self, url: &Url, data: &[u8]) -> Result<Option<[u8; 16]>, HookError> {
        if !self.has_key {
            return Ok(None);
        }
        if self.cancel.is_cancelled() {
            return Err(Box::new(PluginHookError(PluginError::Cancelled)));
        }
        let session = self
            .session
            .as_ref()
            .expect("has_key 为真时已构造 HookSession");
        let request = KeyRequest {
            url: &self.page_url,
            key_url: url,
            raw: data,
            iv: None,
        };
        let key = self
            .runtime
            .block_on(session.key(&request, &self.cancel))
            .map_err(|error| Box::new(PluginHookError(error)) as HookError)?;
        Ok(Some(key))
    }

    fn on_init(&self, url: &Url, data: Vec<u8>) -> Result<Vec<u8>, HookError> {
        self.transform_segment(url, data, true)
    }

    fn on_segment(&self, url: &Url, data: Vec<u8>) -> Result<Vec<u8>, HookError> {
        self.transform_segment(url, data, false)
    }
}

impl HlsHooks {
    fn transform_segment(
        &self,
        url: &Url,
        data: Vec<u8>,
        init: bool,
    ) -> Result<Vec<u8>, HookError> {
        if !self.has_segment {
            return Ok(data);
        }
        if self.cancel.is_cancelled() {
            return Err(Box::new(PluginHookError(PluginError::Cancelled)));
        }
        let session = self
            .session
            .as_ref()
            .expect("has_segment 为真时已构造 HookSession");
        let hook_dir = self
            .hook_dir
            .as_ref()
            .expect("has_segment 为真时已创建临时目录");

        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let input = hook_dir.join(format!("seg-{seq}.in"));
        let output = hook_dir.join(format!("seg-{seq}.out"));
        let _cleanup = TempFiles(input.clone(), output.clone());

        std::fs::write(&input, &data).map_err(|error| {
            Box::new(PluginHookError(PluginError::Disk(format!(
                "写入分片临时文件 {} 失败：{error}",
                input.display()
            )))) as HookError
        })?;

        let request = SegmentRequest {
            url: &self.page_url,
            segment_url: url,
            sequence: None,
            init,
            input: &input,
            output: &output,
        };
        self.runtime
            .block_on(session.segment(&request, &self.cancel))
            .map_err(|error| Box::new(PluginHookError(error)) as HookError)?;

        let file = open_regular_no_follow(&output).map_err(|error| {
            let err = match error.kind() {
                std::io::ErrorKind::NotFound => {
                    PluginError::Crashed("插件未写出处理后的分片文件".to_owned())
                }
                _ if is_symlink_open_error(&error) => {
                    PluginError::Crashed("插件写出的分片输出不得为符号链接".to_owned())
                }
                _ => PluginError::Disk(format!(
                    "打开分片输出文件 {} 失败：{error}",
                    output.display()
                )),
            };
            Box::new(PluginHookError(err)) as HookError
        })?;
        let meta = file.metadata().map_err(|error| {
            Box::new(PluginHookError(PluginError::Disk(format!(
                "检查分片输出文件 {} 失败：{error}",
                output.display()
            )))) as HookError
        })?;
        if !meta.file_type().is_file() {
            return Err(Box::new(PluginHookError(PluginError::Crashed(
                "插件写出的分片输出不是普通文件".to_owned(),
            ))));
        }

        let cap = (data.len() as u64)
            .saturating_mul(4)
            .clamp(MIN_SEGMENT_OUTPUT_CAP, MAX_SEGMENT_OUTPUT);
        if meta.len() > cap {
            return Err(Box::new(PluginHookError(PluginError::Crashed(format!(
                "插件写出的分片文件过大（{} 字节，上限 {cap} 字节）",
                meta.len()
            )))));
        }

        let mut out = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
        file.take(cap.saturating_add(1))
            .read_to_end(&mut out)
            .map_err(|error| {
                Box::new(PluginHookError(PluginError::Disk(format!(
                    "读取分片输出文件 {} 失败：{error}",
                    output.display()
                )))) as HookError
            })?;
        if out.len() as u64 > cap {
            return Err(Box::new(PluginHookError(PluginError::Crashed(format!(
                "插件写出的分片文件超过 {cap} 字节上限"
            )))));
        }
        if out.is_empty() {
            return Err(Box::new(PluginHookError(PluginError::Crashed(
                "插件写出的分片输出为空".to_owned(),
            ))));
        }
        Ok(out)
    }
}

/// 离开作用域时清理一对分片输入/输出临时文件，避免失败或取消时残留。
struct TempFiles(PathBuf, PathBuf);

/// 原子打开不跟随符号链接的只读文件句柄，配合后续 `file.metadata()` 消除 `symlink_metadata` 到 `open` 之间的 TOCTOU。
fn open_regular_no_follow(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // O_NOFOLLOW 拒绝打开符号链接；O_NONBLOCK 防止恶意插件换成命名管道（FIFO）时阻塞线程。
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

fn is_symlink_open_error(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ELOOP)
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

impl Drop for TempFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(&self.1);
    }
}

/// 校验并整理附加查询参数串：去掉前导 `?` / `&`，拒绝包含 `#` 或 ASCII 控制字符的值。
fn clean_query(raw: &str) -> Result<Option<String>, PluginError> {
    let trimmed = raw.trim().trim_start_matches(['?', '&']);
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains('#') || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(PluginError::Crashed(format!(
            "HLS 附加查询参数包含非法字符：{raw:?}"
        )));
    }
    Ok(Some(trimmed.to_owned()))
}

/// 将已校验的原始查询参数串 `extra` 追加到 `url` 的查询部分，保留原有百分比编码不被二次转义。
fn append_query(url: &mut Url, extra: &str) {
    let merged = match url.query() {
        Some(existing) if !existing.is_empty() => format!("{existing}&{extra}"),
        _ => extra.to_owned(),
    };
    url.set_query(Some(&merged));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_query_preserves_existing_and_percent_encoding() {
        let mut bare = Url::parse("https://cdn.example/seg/0.ts").unwrap();
        let extra = clean_query("?token=abc%2F123&exp=999").unwrap().unwrap();
        append_query(&mut bare, &extra);
        assert_eq!(
            bare.as_str(),
            "https://cdn.example/seg/0.ts?token=abc%2F123&exp=999"
        );

        let mut with_q = Url::parse("https://cdn.example/seg/0.ts?id=1").unwrap();
        let extra = clean_query("&sig=a%2Bb").unwrap().unwrap();
        append_query(&mut with_q, &extra);
        assert_eq!(
            with_q.as_str(),
            "https://cdn.example/seg/0.ts?id=1&sig=a%2Bb"
        );
    }

    #[test]
    fn clean_query_rejects_fragments_and_controls() {
        assert_eq!(clean_query("  ?&  ").unwrap(), None);
        assert!(clean_query("a=1#frag").is_err());
        assert!(clean_query("a=1\r\nX-Inject: 1").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn open_regular_no_follow_rejects_symlink() {
        let dir = std::env::temp_dir().join(format!("solen-hooks-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("secret.txt");
        let link = dir.join("seg-0.out");
        std::fs::write(&target, b"secret").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = open_regular_no_follow(&link).unwrap_err();
        assert!(is_symlink_open_error(&err), "预期 ELOOP，实际：{err:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
