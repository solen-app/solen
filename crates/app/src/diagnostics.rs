//! 诊断包导出与严格脱敏：将环境摘要、脱敏后的设置与插件结构化元信息、应用日志、崩溃日志与失败任务摘要打包为
//! 单个 `.zip` 归档。
//!
//! 物理路径层排除铁律（见 `docs/design/plugin-ui.md` 第 8.4.4 节）：
//! 导出逻辑采用白名单受控采集并叠加物理路径排除守卫，绝不打开、枚举或打包以下路径中的任何文件名或字节：
//! - `<plugins_root>/installed/*/data/**`（含 TDLib `td.binlog` / `db.sqlite`、OAuth 令牌、Cookie 等）
//! - `<plugins_root>/installed/*/cache/**`（含下载暂存与临时文件）
//! - `<plugins_root>/installed/*/verified/**`（含宿主核验中转片段）
//! - `<plugins_root>/staging/**`
//! - `tasks.sqlite`、`-wal`、`-shm`、`-journal`、`.lock`、`.instance`、`control.json`、`browser-bridge.json`、`webview/**`

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use hs_m3u8_core::Proxy;
use serde::Serialize;
use serde_json::{Value, json};
use solen_plugin::{
    Isolation, SandboxBackend, SandboxSupport, SandboxUnsupportedReason, SettingKind,
    UnisolatedReason,
};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::batch::{Batch, BatchPhase, BatchProbeState, BatchUnusable};
use crate::crash::{civil_from_days, format_utc};
use crate::plugins::{PluginAccountState, PluginInfo, PluginSource, PluginState};
use crate::redact::{redact_path, redact_text, redact_url};
use crate::{
    Error, FailureKind, IoAction, Kind, ManagedBy, PluginRepo, Settings, SiteChoice, Status, Task,
    TaskId,
};

/// 进程内应用日志环形缓冲区上限（条数）。
const MAX_APP_LOG_ENTRIES: usize = 500;
/// 单个外部应用日志或崩溃日志文件的最大读取字节数（1 MiB）。
const MAX_SINGLE_LOG_BYTES: u64 = 1 << 20;
/// 全部外部应用日志文件合计最大纳入字节数（2 MiB）。
const MAX_TOTAL_APP_LOG_BYTES: u64 = 2 << 20;
/// 最多纳入多少份崩溃日志与外部应用日志文件。
const MAX_CRASH_FILES: usize = 20;
const MAX_APP_LOG_FILES: usize = 10;

/// 构建时由 `build.rs` 注入的提交哈希。
pub const BUILD_COMMIT: &str = env!("SOLEN_BUILD_COMMIT");

/// 桌面端渲染器状态摘要（由界面层可选传入，业务层不依赖界面框架）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RendererSummary {
    /// 渲染状态标识（如 `"gpu"`、`"software-fallback"`、`"stopped"`、`"headless"`）
    pub status: String,
    /// 是否因软件渲染器主动降级
    pub software: bool,
    /// 脱敏后的原因或适配器摘要
    pub detail: Option<String>,
}

/// 导出诊断包时由调用方补充的运行环境上下文。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiagnosticsContext {
    /// 是否为便携模式（Windows 程序旁 `data/`）
    pub portable: Option<bool>,
    /// 安装来源标记（若省略则按当前可执行文件目录自动探测）
    pub managed_by: Option<ManagedBy>,
    /// 渲染器摘要（桌面端提供，无界面模式为 None）
    pub renderer: Option<RendererSummary>,
    /// 可选用户主目录，用于脱敏配置与路径中的用户名
    pub home_dir: Option<PathBuf>,
    /// 调用方附带的额外运行日志行（写入前同样全量脱敏）
    pub extra_logs: Vec<String>,
}

/// 诊断包导出结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticsReport {
    /// 实际生成的 `.zip` 归档路径
    pub path: PathBuf,
    /// `.zip` 文件字节数
    pub bytes: u64,
    /// 归档内的条目路径列表（按写入顺序）
    pub entries: Vec<String>,
    /// 纳入的崩溃日志份数
    pub crash_logs: usize,
    /// 纳入的失败任务摘要条数
    pub failed_tasks: usize,
}

/// 生成默认的诊断包文件名：`solen-diagnostics-YYYYMMDD-HHMMSS.zip`（UTC）。
pub fn default_diagnostics_filename() -> String {
    let now = unix_now_secs();
    format_diagnostics_filename(now)
}

fn format_diagnostics_filename(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("solen-diagnostics-{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}.zip")
}

/// 进程内环形运行日志缓冲：写入即经 [`redact_text`] 脱敏，防止敏感凭据进入诊断日志。
#[derive(Debug, Default)]
pub(crate) struct AppLog {
    entries: VecDeque<String>,
}

impl AppLog {
    /// 追加一条带 UTC 时间戳的脱敏日志行。
    pub(crate) fn push(&mut self, category: &str, message: &str) {
        let now = format_utc(unix_now_secs());
        let safe_cat = redact_text(category);
        let safe_msg = redact_text(message).replace(['\r', '\n'], " ");
        let line = format!("{now} [{safe_cat}] {safe_msg}");
        if self.entries.len() >= MAX_APP_LOG_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(line);
    }

    /// 导出当前缓冲区的全部日志行快照。
    pub(crate) fn snapshot(&self) -> Vec<String> {
        self.entries.iter().cloned().collect()
    }
}

/// 导出诊断包所需的全部内存快照（无任何锁持有）。
pub(crate) struct ExportSnapshot {
    pub data_root: Option<PathBuf>,
    pub plugins_root: PathBuf,
    pub settings: Settings,
    pub pikpak_configured: bool,
    pub plugins: Vec<PluginInfo>,
    pub plugin_repos: Vec<PluginRepo>,
    pub plugin_sites: Vec<SiteChoice>,
    pub tasks: Vec<Task>,
    pub incognito_tasks: HashSet<TaskId>,
    pub batches: Vec<Batch>,
    pub memory_logs: Vec<String>,
}

/// 物理路径层排除守卫：判定 `path` 是否落入严禁读取、枚举或打包的敏感目录或原始数据库/控制文件。
pub fn is_excluded_path(path: &Path, data_root: Option<&Path>, plugins_root: &Path) -> bool {
    let norm_path = normalize_lexical(path);
    let norm_plugins = normalize_lexical(plugins_root);
    if is_excluded_under_plugins(&norm_path, &norm_plugins) {
        return true;
    }
    if let (Ok(canon_path), Ok(canon_plugins)) =
        (fs::canonicalize(path), fs::canonicalize(plugins_root))
        && is_excluded_under_plugins(&canon_path, &canon_plugins)
    {
        return true;
    }
    if let Some(root) = data_root {
        let norm_root = normalize_lexical(root);
        if is_excluded_under_data(&norm_path, &norm_root) {
            return true;
        }
        if let (Ok(canon_path), Ok(canon_root)) = (fs::canonicalize(path), fs::canonicalize(root))
            && is_excluded_under_data(&canon_path, &canon_root)
        {
            return true;
        }
    }
    false
}

fn is_excluded_under_plugins(path: &Path, plugins_root: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(plugins_root) else {
        return false;
    };
    let mut parts = rel.components().filter_map(|comp| match comp {
        Component::Normal(seg) => seg.to_str(),
        _ => None,
    });
    match parts.next() {
        Some("staging") => true,
        Some("installed") => {
            let Some(_plugin_id) = parts.next() else {
                return false;
            };
            matches!(parts.next(), Some("data" | "cache" | "verified"))
        }
        _ => false,
    }
}

fn is_excluded_under_data(path: &Path, data_root: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(data_root) else {
        return false;
    };
    let mut parts = rel.components().filter_map(|comp| match comp {
        Component::Normal(seg) => seg.to_str(),
        _ => None,
    });
    let Some(first) = parts.next() else {
        return false;
    };
    if first.eq_ignore_ascii_case("webview") {
        return true;
    }
    if parts.next().is_none()
        && matches!(
            first.to_ascii_lowercase().as_str(),
            "tasks.sqlite"
                | "tasks.sqlite-wal"
                | "tasks.sqlite-shm"
                | "tasks.sqlite-journal"
                | "tasks.sqlite.lock"
                | "tasks.sqlite.instance"
                | "control.json"
                | "control.json.new"
                | "browser-bridge.json"
                | "browser-bridge.json.new"
        )
    {
        return true;
    }
    false
}

/// 纯词法路径规范化（不访问文件系统、不解析符号链接），折叠 `.` 与 `..`。
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// 执行诊断包生成并原子写入 `dest`（`.zip` 归档）。
pub(crate) fn write_bundle(
    dest: &Path,
    snapshot: ExportSnapshot,
    context: DiagnosticsContext,
) -> Result<DiagnosticsReport, Error> {
    if !dest.is_absolute() {
        return Err(Error::InvalidInput(format!(
            "诊断包路径应为绝对路径：{}",
            dest.display()
        )));
    }
    if is_excluded_path(dest, snapshot.data_root.as_deref(), &snapshot.plugins_root) {
        return Err(Error::InvalidInput(
            "诊断包不能写入受保护的内部数据目录".to_owned(),
        ));
    }
    if let Ok(meta) = fs::symlink_metadata(dest) {
        if meta.is_dir() {
            return Err(Error::InvalidInput(format!(
                "目标路径是目录而非文件：{}",
                dest.display()
            )));
        }
        if meta.file_type().is_symlink() {
            return Err(Error::InvalidInput(format!(
                "拒绝覆盖符号链接：{}",
                dest.display()
            )));
        }
    }
    let parent = dest
        .parent()
        .ok_or_else(|| Error::InvalidInput(format!("目标路径缺少父目录：{}", dest.display())))?;
    fs::create_dir_all(parent).map_err(|cause| Error::Io {
        action: IoAction::Create,
        path: parent.to_path_buf(),
        cause,
    })?;

    let home = context.home_dir.as_deref();
    let exported_at = format_utc(unix_now_secs());
    let env_json = build_environment_json(&snapshot, &context, &exported_at, home);
    let settings_json = build_settings_json(&snapshot.settings, snapshot.pikpak_configured, home);
    let plugins_json = build_plugins_json(
        &snapshot.plugins,
        &snapshot.plugin_repos,
        &snapshot.plugin_sites,
        home,
    );
    let (failures_json, failed_tasks) = build_failures_json(
        &snapshot.tasks,
        &snapshot.incognito_tasks,
        &snapshot.batches,
    );

    // 采集应用日志（内存运行日志 + 外部白名单 `<data_root>/logs/`）与崩溃日志（`<data_root>/crashes/`）
    let mut app_log_sections = Vec::new();
    if !snapshot.memory_logs.is_empty() || !context.extra_logs.is_empty() {
        let mut combined = String::new();
        combined.push_str("# Runtime events (in-memory)\n");
        for line in &snapshot.memory_logs {
            combined.push_str(&redact_text(line));
            combined.push('\n');
        }
        for line in &context.extra_logs {
            combined.push_str(&redact_text(line));
            combined.push('\n');
        }
        app_log_sections.push(("logs/app.log".to_owned(), combined));
    } else {
        app_log_sections.push((
            "logs/app.log".to_owned(),
            "# Runtime events (in-memory)\n(none)\n".to_owned(),
        ));
    }

    if let Some(root) = snapshot.data_root.as_deref() {
        let disk_logs = collect_redacted_text_files(
            &root.join("logs"),
            root,
            &snapshot.plugins_root,
            MAX_APP_LOG_FILES,
            MAX_SINGLE_LOG_BYTES,
            MAX_TOTAL_APP_LOG_BYTES,
            &[".log", ".txt"],
        );
        for (name, content) in disk_logs {
            let entry_name = if name == "app.log" {
                "logs/disk-app.log".to_owned()
            } else {
                format!("logs/{name}")
            };
            app_log_sections.push((entry_name, content));
        }
    }

    let crash_files = match snapshot.data_root.as_deref() {
        Some(root) => collect_redacted_text_files(
            &root.join("crashes"),
            root,
            &snapshot.plugins_root,
            MAX_CRASH_FILES,
            MAX_SINGLE_LOG_BYTES,
            MAX_SINGLE_LOG_BYTES * MAX_CRASH_FILES as u64,
            &[".log"],
        ),
        None => Vec::new(),
    };

    let (tmp_path, tmp_file) = create_temp_file(parent)?;
    let write_result = (|| -> Result<Vec<String>, Error> {
        let mut entries = Vec::new();
        let mut zip = ZipWriter::new(tmp_file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        let mut add_json = |name: &str, value: &Value| -> Result<(), Error> {
            let pretty = serde_json::to_string_pretty(value)
                .map_err(|error| Error::InvalidInput(format!("序列化 {name} 失败：{error}")))?;
            write_zip_entry(&mut zip, options, name, pretty.as_bytes(), dest)?;
            entries.push(name.to_owned());
            Ok(())
        };

        add_json("environment.json", &env_json)?;
        add_json("settings.json", &settings_json)?;
        add_json("plugins.json", &plugins_json)?;
        add_json("failures.json", &failures_json)?;

        for (name, content) in &app_log_sections {
            write_zip_entry(&mut zip, options, name, content.as_bytes(), dest)?;
            entries.push(name.clone());
        }
        for (name, content) in &crash_files {
            let entry_name = format!("crashes/{name}");
            write_zip_entry(&mut zip, options, &entry_name, content.as_bytes(), dest)?;
            entries.push(entry_name);
        }

        let file = zip.finish().map_err(|error| Error::Io {
            action: IoAction::Create,
            path: dest.to_path_buf(),
            cause: std::io::Error::other(error.to_string()),
        })?;
        file.sync_all().map_err(|cause| Error::Io {
            action: IoAction::Create,
            path: dest.to_path_buf(),
            cause,
        })?;
        Ok(entries)
    })();

    let entries = match write_result {
        Ok(entries) => entries,
        Err(error) => {
            let _cleaned = fs::remove_file(&tmp_path);
            return Err(error);
        }
    };

    if let Err(cause) = fs::rename(&tmp_path, dest) {
        let _cleaned = fs::remove_file(&tmp_path);
        return Err(Error::Io {
            action: IoAction::Create,
            path: dest.to_path_buf(),
            cause,
        });
    }

    let bytes = fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    Ok(DiagnosticsReport {
        path: dest.to_path_buf(),
        bytes,
        entries,
        crash_logs: crash_files.len(),
        failed_tasks,
    })
}

fn write_zip_entry(
    zip: &mut ZipWriter<File>,
    options: SimpleFileOptions,
    name: &str,
    bytes: &[u8],
    dest: &Path,
) -> Result<(), Error> {
    zip.start_file(name, options).map_err(|error| Error::Io {
        action: IoAction::Create,
        path: dest.to_path_buf(),
        cause: std::io::Error::other(error.to_string()),
    })?;
    zip.write_all(bytes).map_err(|cause| Error::Io {
        action: IoAction::Create,
        path: dest.to_path_buf(),
        cause,
    })?;
    Ok(())
}

fn create_temp_file(dir: &Path) -> Result<(PathBuf, File), Error> {
    let pid = std::process::id();
    let mut opts = fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    for seq in 0..1000u32 {
        let candidate = dir.join(format!(".solen-diagnostics-{pid}-{seq:03}.tmp"));
        match opts.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(cause) => {
                return Err(Error::Io {
                    action: IoAction::Create,
                    path: candidate,
                    cause,
                });
            }
        }
    }
    Err(Error::Io {
        action: IoAction::Create,
        path: dir.to_path_buf(),
        cause: std::io::Error::new(std::io::ErrorKind::AlreadyExists, "无法创建临时诊断包文件"),
    })
}

/// 仅从受控目录 `dir` 读取符合后缀且非符号链接的普通文本文件，强制经物理路径排除守卫与全向量脱敏。
fn collect_redacted_text_files(
    dir: &Path,
    data_root: &Path,
    plugins_root: &Path,
    max_files: usize,
    max_single_bytes: u64,
    max_total_bytes: u64,
    extensions: &[&str],
) -> Vec<(String, String)> {
    if is_excluded_path(dir, Some(data_root), plugins_root) {
        return Vec::new();
    }
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return Vec::new();
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() || file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if is_excluded_path(&path, Some(data_root), plugins_root) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with('.') || name.contains('/') || name.contains('\\') {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if !extensions.iter().any(|ext| lower.ends_with(ext)) {
            continue;
        }
        files.push((name, path));
    }
    // 字典序倒序取最新的（崩溃日志带零填充时间戳，字典序即时间序），输出按正序
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.truncate(max_files);
    files.reverse();

    let mut total_bytes: u64 = 0;
    let mut out = Vec::new();
    for (name, path) in files {
        if total_bytes >= max_total_bytes {
            break;
        }
        let Ok(file) = crate::file::open_no_follow(&path) else {
            continue;
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let remaining = max_total_bytes.saturating_sub(total_bytes);
        let limit = max_single_bytes.min(remaining);
        let mut raw = Vec::new();
        let mut reader = file.take(limit + 1);
        if reader.read_to_end(&mut raw).is_err() {
            continue;
        }
        let truncated = raw.len() as u64 > limit;
        if truncated {
            raw.truncate(limit as usize);
        }
        total_bytes = total_bytes.saturating_add(raw.len() as u64);
        let text = String::from_utf8_lossy(&raw);
        let mut safe = redact_text(&text);
        if truncated {
            safe.push_str("\n... [truncated]\n");
        }
        out.push((name, safe));
    }
    out
}

fn build_environment_json(
    snapshot: &ExportSnapshot,
    context: &DiagnosticsContext,
    exported_at: &str,
    home: Option<&Path>,
) -> Value {
    let managed = context.managed_by.clone().or_else(crate::detect_managed_by);
    let sandbox = match solen_plugin::sandbox_support() {
        SandboxSupport::Supported(backend) => json!({
            "supported": true,
            "backend": sandbox_backend_code(backend),
            "detail": backend.to_string(),
        }),
        SandboxSupport::Unsupported(reason) => json!({
            "supported": false,
            "reason": sandbox_reason_code(reason),
            "detail": reason.to_string(),
        }),
    };
    let renderer = context.renderer.as_ref().map(|r| {
        json!({
            "status": r.status,
            "software": r.software,
            "detail": r.detail.as_deref().map(redact_text),
        })
    });
    let data_dir_summary = snapshot.data_root.as_deref().map(|root| {
        json!({
            "exists": root.is_dir(),
            "path": redact_path(root, home),
        })
    });
    json!({
        "exportedAt": exported_at,
        "solenVersion": env!("CARGO_PKG_VERSION"),
        "buildCommit": BUILD_COMMIT,
        "os": std::env::consts::OS,
        "osVersion": detect_os_version(),
        "arch": std::env::consts::ARCH,
        "portable": context.portable.unwrap_or(false),
        "managedBy": managed.as_ref().map(ManagedBy::id),
        "dataDir": data_dir_summary,
        "renderer": renderer,
        "sandbox": sandbox,
    })
}

fn sandbox_backend_code(backend: SandboxBackend) -> String {
    match backend {
        SandboxBackend::MacosSeatbelt => "macos-seatbelt".to_owned(),
        SandboxBackend::LinuxLandlock { abi } => format!("linux-landlock-v{abi}"),
    }
}

fn sandbox_reason_code(reason: SandboxUnsupportedReason) -> &'static str {
    match reason {
        SandboxUnsupportedReason::Windows => "windows-unsupported",
        SandboxUnsupportedReason::MissingSymbol(_) => "missing-symbol",
        SandboxUnsupportedReason::MissingHelper(_) => "missing-helper",
        SandboxUnsupportedReason::KernelUnsupported => "kernel-unsupported",
        SandboxUnsupportedReason::KernelDisabled => "kernel-disabled",
        SandboxUnsupportedReason::OtherPlatform => "other-platform",
    }
}

fn detect_os_version() -> String {
    #[cfg(target_os = "macos")]
    {
        if let Ok(plist) = fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist") {
            let name = extract_plist_string(&plist, "ProductName");
            let version = extract_plist_string(&plist, "ProductVersion");
            let build = extract_plist_string(&plist, "ProductBuildVersion");
            if let Some(version) = version {
                return match (name, build) {
                    (Some(name), Some(build)) => format!("{name} {version} ({build})"),
                    (Some(name), None) => format!("{name} {version}"),
                    (None, Some(build)) => format!("macOS {version} ({build})"),
                    (None, None) => format!("macOS {version}"),
                };
            }
        }
        "macOS".to_owned()
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = fs::read_to_string("/etc/os-release") {
            for line in text.lines() {
                if let Some(val) = line.strip_prefix("PRETTY_NAME=") {
                    let trimmed = val.trim().trim_matches('"');
                    if !trimmed.is_empty() {
                        return trimmed.to_owned();
                    }
                }
            }
        }
        "Linux".to_owned()
    }
    #[cfg(target_os = "windows")]
    {
        let os = std::env::var("OS").unwrap_or_else(|_| "Windows".to_owned());
        os
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        std::env::consts::OS.to_owned()
    }
}

#[cfg(target_os = "macos")]
fn extract_plist_string(plist: &str, key: &str) -> Option<String> {
    let needle = format!("<key>{key}</key>");
    let start = plist.find(&needle)? + needle.len();
    let rest = &plist[start..];
    let val_start = rest.find("<string>")? + "<string>".len();
    let val_rest = &rest[val_start..];
    let val_end = val_rest.find("</string>")?;
    Some(val_rest[..val_end].trim().to_owned())
}

fn build_settings_json(settings: &Settings, pikpak_configured: bool, home: Option<&Path>) -> Value {
    let proxy = match &settings.proxy {
        Proxy::System => json!({ "mode": "system" }),
        Proxy::Direct => json!({ "mode": "direct" }),
        Proxy::Url(url) => json!({ "mode": "custom", "url": redact_url(url) }),
    };
    let torrent_proxy = settings.torrent_proxy.as_ref().map(redact_url);
    let categories: BTreeMap<String, Value> = crate::Category::ALL
        .iter()
        .map(|&cat| {
            let rule = settings.categories.get(cat);
            (
                cat.code().to_owned(),
                json!({
                    "extensions": rule.extensions,
                    "folder": rule.folder.as_deref().map(|p| redact_path(p, home)),
                }),
            )
        })
        .collect();
    let seeding = match settings.seeding {
        crate::Seeding::Off => json!({ "mode": "off" }),
        crate::Seeding::Until {
            ratio_percent,
            minutes,
        } => json!({
            "mode": "until",
            "ratioPercent": ratio_percent.map(std::num::NonZeroU32::get),
            "minutes": minutes.map(std::num::NonZeroU32::get),
        }),
    };
    json!({
        "folder": settings.folder.as_deref().map(|p| redact_path(p, home)),
        "proxy": proxy,
        "theme": match settings.theme {
            crate::Theme::Eclipse => "eclipse",
            crate::Theme::BloodMoon => "blood-moon",
        },
        "language": settings.language.map(crate::Language::tag).unwrap_or("system"),
        "seeding": seeding,
        "uploadLimit": settings.upload_limit.map(std::num::NonZeroU32::get),
        "checkUpdates": settings.check_updates,
        "torrentProxy": torrent_proxy,
        "torrentPort": settings.torrent_port,
        "dhtBootstrapNodes": settings.dht_bootstrap_nodes,
        "webPreference": match settings.web_preference {
            crate::web::Preference::Compatible => "compatible",
            crate::web::Preference::Quality => "quality",
        },
        "maxHeight": settings.max_height.map(std::num::NonZeroU32::get),
        "confirmBeforeStart": settings.confirm_before_start,
        "webPages": settings.web_pages,
        "controlEnabled": settings.control_enabled,
        "controlPort": settings.control_port.get(),
        "maxConcurrent": settings.max_concurrent,
        "downloadLimit": settings.download_limit.map(std::num::NonZeroU64::get),
        "categorize": settings.categorize,
        "categories": categories,
        "onDuplicate": settings.on_duplicate.code(),
        "checksum": settings.checksum.code(),
        "browser": {
            "autoTakeover": settings.browser.auto_takeover,
            "minSizeBytes": settings.browser.min_size_bytes,
            "extensions": settings.browser.extensions,
            "excludedSites": settings.browser.excluded_sites,
        },
        "cloudAccountConfigured": pikpak_configured,
    })
}

/// 严格遵循 `docs/design/plugin-ui.md` 第 8.4.4 节导出插件结构化元信息：
/// - 仅导出 `id`、协议版本、版本、来源仓库与渠道、提交哈希、启用与沙盒隔离状态、权限、`secret` 仅记布尔 `configured`
///   的设置概要，以及 `plugin_account` 按 `active` / `expired` 聚合的个数统计；
/// - 绝不导出 `account_id`、`name`、`handle`、`detail`、`detail_i18n` 原文或任何 `secret` 设置原文。
fn build_plugins_json(
    plugins: &[PluginInfo],
    repos: &[PluginRepo],
    sites: &[SiteChoice],
    home: Option<&Path>,
) -> Value {
    let repo_list: Vec<Value> = repos
        .iter()
        .map(|repo| {
            json!({
                "repository": repo.repository,
                "builtin": repo.builtin,
            })
        })
        .collect();
    let site_list: Vec<Value> = sites
        .iter()
        .map(|site| {
            json!({
                "host": site.host,
                "chosen": site.chosen,
                "plugins": site.plugins,
            })
        })
        .collect();
    let plugin_list: Vec<Value> = plugins
        .iter()
        .map(|plugin| {
            let source = plugin.source.as_ref().map(|src| match src {
                PluginSource::Repo {
                    repository,
                    channel,
                } => json!({
                    "kind": "repo",
                    "repository": repository,
                    "channel": channel,
                }),
                PluginSource::GitHub {
                    repository,
                    tag,
                    path,
                } => json!({
                    "kind": "github",
                    "repository": repository,
                    "tag": tag,
                    "path": path,
                }),
                PluginSource::Local { dir } => json!({
                    "kind": "local",
                    "dir": redact_path(dir, home),
                }),
            });
            let state = match &plugin.state {
                PluginState::Pending => json!({ "kind": "pending" }),
                PluginState::Installing(progress) => {
                    json!({ "kind": "installing", "stage": format!("{:?}", progress.stage) })
                }
                PluginState::Ready => json!({ "kind": "ready" }),
                PluginState::Updating(progress) => {
                    json!({ "kind": "updating", "stage": format!("{:?}", progress.stage) })
                }
                PluginState::Failed(reason) => {
                    json!({ "kind": "failed", "reason": redact_text(reason) })
                }
                PluginState::UpdateFailed(reason) => {
                    json!({ "kind": "update-failed", "reason": redact_text(reason) })
                }
                PluginState::Broken(reason) => {
                    json!({ "kind": "broken", "reason": redact_text(reason) })
                }
            };
            let isolation = plugin.isolation.as_ref().map(isolation_json);
            let settings: Vec<Value> = plugin
                .settings
                .iter()
                .map(|setting| match &setting.def.kind {
                    SettingKind::Secret => {
                        let configured = setting.value.as_bool().unwrap_or(false);
                        json!({
                            "key": setting.def.key,
                            "kind": "secret",
                            "configured": configured,
                        })
                    }
                    SettingKind::String { .. } => {
                        let safe = setting.value.as_str().map(redact_text);
                        json!({
                            "key": setting.def.key,
                            "kind": "string",
                            "value": safe,
                        })
                    }
                    SettingKind::Bool { .. } => json!({
                        "key": setting.def.key,
                        "kind": "bool",
                        "value": setting.value,
                    }),
                    SettingKind::Enum { .. } => json!({
                        "key": setting.def.key,
                        "kind": "enum",
                        "value": setting.value,
                    }),
                    SettingKind::Choice { .. } => json!({
                        "key": setting.def.key,
                        "kind": "choice",
                        "value": setting.value.as_str().map(redact_text),
                    }),
                })
                .collect();
            let active_accounts = plugin
                .accounts
                .iter()
                .filter(|acct| acct.state == PluginAccountState::Active)
                .count();
            let expired_accounts = plugin
                .accounts
                .iter()
                .filter(|acct| acct.state == PluginAccountState::Expired)
                .count();
            json!({
                "id": plugin.id,
                "protocol": plugin.protocol,
                "version": plugin.version,
                "source": source,
                "commit": plugin.commit,
                "enabled": plugin.enabled,
                "autoUpdate": plugin.auto_update,
                "state": state,
                "isolation": isolation,
                "ops": plugin.ops,
                "permissions": plugin.permissions,
                "settings": settings,
                "accounts": {
                    "active": active_accounts,
                    "expired": expired_accounts,
                },
            })
        })
        .collect();
    json!({
        "repos": repo_list,
        "sites": site_list,
        "plugins": plugin_list,
    })
}

fn isolation_json(isolation: &Isolation) -> Value {
    match isolation {
        Isolation::Isolated(backend) => json!({
            "isolated": true,
            "backend": sandbox_backend_code(*backend),
            "detail": backend.to_string(),
        }),
        Isolation::Unisolated(reason) => json!({
            "isolated": false,
            "reason": match reason {
                UnisolatedReason::BrowserCookiesPermission => "browser-cookies",
                UnisolatedReason::Platform(p) => sandbox_reason_code(*p),
            },
            "detail": reason.to_string(),
        }),
    }
}

fn build_failures_json(
    tasks: &[Task],
    incognito_tasks: &HashSet<TaskId>,
    batches: &[Batch],
) -> (Value, usize) {
    let mut by_status: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut by_kind: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut failed_tasks = Vec::new();

    for task in tasks {
        let status_key = match &task.status {
            Status::Preparing => "preparing",
            Status::Waiting(_) => "waiting",
            Status::Running => "running",
            Status::Queued => "queued",
            Status::Paused => "paused",
            Status::Failed(_) => "failed",
            Status::Done => "done",
            Status::DiscardUnfinished => "discard-unfinished",
        };
        *by_status.entry(status_key).or_insert(0) += 1;

        let kind_key = task_kind_code(&task.spec.kind);
        *by_kind.entry(kind_key).or_insert(0) += 1;

        if let Status::Failed(failure) = &task.status {
            let http_status = match failure.kind {
                FailureKind::Status(code) => Some(code),
                _ => None,
            };
            let stage = infer_failure_stage(task, failure.kind);
            let url_summary = redact_url(&task.spec.url);
            let host = task.spec.url.host_str().map(str::to_owned);
            let source_page = task.spec.source_page.as_ref().map(redact_url);
            let plugin_id = task.spec.web().map(|w| w.plugin.as_str());
            failed_tasks.push(json!({
                "taskId": task.id.0,
                "kind": kind_key,
                "failureKind": failure.kind.code(),
                "httpStatus": http_status,
                "stage": stage,
                "host": host,
                "url": url_summary,
                "sourcePage": source_page,
                "sourceBrowser": task.spec.source_browser.map(|b| b.code()),
                "plugin": plugin_id,
                "incognito": incognito_tasks.contains(&task.id),
                "hasHeaders": !task.spec.headers.is_empty(),
                "error": redact_text(&failure.message),
                "createdAt": task.created_at,
                "webSavedBytes": task.web_saved_bytes,
            }));
        }
    }

    let preview_batches = batches
        .iter()
        .filter(|b| b.phase == BatchPhase::Previewing)
        .count();
    let active_batches = batches
        .iter()
        .filter(|b| b.phase == BatchPhase::Active)
        .count();
    let mut batch_failures = Vec::new();
    for batch in batches {
        for item in &batch.items {
            if let BatchProbeState::Unusable { reason } = &item.probe_state {
                let (code, detail) = batch_unusable_summary(reason);
                batch_failures.push(json!({
                    "batchId": batch.id.0,
                    "itemId": item.id.0,
                    "reason": code,
                    "detail": detail,
                    "host": item.url.as_ref().and_then(|u| u.host_str()).map(str::to_owned),
                    "url": item.url.as_ref().map(redact_url),
                }));
            }
        }
    }

    let failed_count = failed_tasks.len();
    let summary = json!({
        "taskCounts": {
            "total": tasks.len(),
            "byStatus": by_status,
            "byKind": by_kind,
        },
        "failedTasks": failed_tasks,
        "batches": {
            "total": batches.len(),
            "previewing": preview_batches,
            "active": active_batches,
            "unusableItems": batch_failures,
        },
    });
    (summary, failed_count)
}

fn task_kind_code(kind: &Kind) -> &'static str {
    match kind {
        Kind::Pending(_) => "pending",
        Kind::Hls(_) => "hls",
        Kind::File(_) => "file",
        Kind::Torrent(_) => "torrent",
        Kind::Cloud(_) => "cloud",
        Kind::Web(_) => "web",
    }
}

fn infer_failure_stage(task: &Task, kind: FailureKind) -> &'static str {
    if task.spec.pending().is_some() {
        return "prepare";
    }
    if task.write_only
        || matches!(
            kind,
            FailureKind::Mp4Unsupported | FailureKind::NothingToWrite
        )
    {
        return "write";
    }
    match &task.spec.kind {
        Kind::Pending(_) => "prepare",
        Kind::Hls(_) => "download-hls",
        Kind::File(_) => "download-file",
        Kind::Torrent(_) => "download-torrent",
        Kind::Cloud(_) => "cloud-offload",
        Kind::Web(_) => match kind {
            FailureKind::WebLogin
            | FailureKind::WebGeo
            | FailureKind::WebExtract
            | FailureKind::WebGone
            | FailureKind::WebChanged
            | FailureKind::WebBlocked
            | FailureKind::WebCookies(_)
            | FailureKind::WebCookiesDenied
            | FailureKind::Plugin => "resolve-web",
            _ => "download-web",
        },
    }
}

fn batch_unusable_summary(reason: &BatchUnusable) -> (&'static str, Option<String>) {
    match reason {
        BatchUnusable::Drm => ("drm", None),
        BatchUnusable::InvalidLink { detail } => ("invalid-link", Some(redact_text(detail))),
        BatchUnusable::DeadLink { status, detail } => {
            let suffix = status
                .map(|code| format!("HTTP {code} "))
                .unwrap_or_default();
            (
                "dead-link",
                Some(format!("{suffix}{}", redact_text(detail))),
            )
        }
        BatchUnusable::Unsupported { detail } => ("unsupported", Some(redact_text(detail))),
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excluded_paths_match_plugin_data_cache_verified_staging_and_db_files() {
        let data_root = Path::new("/tmp/solen-data");
        let plugins_root = data_root.join("plugins");
        assert!(is_excluded_path(
            &plugins_root.join("installed/telegram/data/accounts/acct-abc/td.binlog"),
            Some(data_root),
            &plugins_root,
        ));
        assert!(is_excluded_path(
            &plugins_root.join("installed/telegram/cache/tmp/part.bin"),
            Some(data_root),
            &plugins_root,
        ));
        assert!(is_excluded_path(
            &plugins_root.join("installed/telegram/verified/task-1/out.mp4"),
            Some(data_root),
            &plugins_root,
        ));
        assert!(is_excluded_path(
            &plugins_root.join("staging/pkg.zip"),
            Some(data_root),
            &plugins_root,
        ));
        assert!(is_excluded_path(
            &data_root.join("tasks.sqlite"),
            Some(data_root),
            &plugins_root,
        ));
        assert!(is_excluded_path(
            &data_root.join("tasks.sqlite-wal"),
            Some(data_root),
            &plugins_root,
        ));
        assert!(is_excluded_path(
            &data_root.join("tasks.sqlite-shm"),
            Some(data_root),
            &plugins_root,
        ));
        assert!(is_excluded_path(
            &data_root.join("control.json"),
            Some(data_root),
            &plugins_root,
        ));
        assert!(is_excluded_path(
            &data_root.join("webview/Cookies"),
            Some(data_root),
            &plugins_root,
        ));
        // 合法的日志与崩溃日志允许读取
        assert!(!is_excluded_path(
            &data_root.join("crashes/solen-crash-0000000001-000001-000.log"),
            Some(data_root),
            &plugins_root,
        ));
        assert!(!is_excluded_path(
            &data_root.join("logs/app.log"),
            Some(data_root),
            &plugins_root,
        ));
    }

    #[test]
    fn default_filename_format_is_deterministic() {
        assert_eq!(
            format_diagnostics_filename(0),
            "solen-diagnostics-19700101-000000.zip"
        );
        assert_eq!(
            format_diagnostics_filename(1_765_238_400),
            "solen-diagnostics-20251209-000000.zip"
        );
    }

    #[test]
    fn app_log_ring_buffer_redacts_and_caps_entries() {
        let mut log = AppLog::default();
        for i in 0..(MAX_APP_LOG_ENTRIES + 5) {
            log.push(
                "test",
                &format!("item {i} Authorization: Bearer secret-{i}"),
            );
        }
        let entries = log.snapshot();
        assert_eq!(entries.len(), MAX_APP_LOG_ENTRIES);
        assert!(entries[0].contains("item 5"));
        for line in &entries {
            assert!(!line.contains("secret-"), "{line}");
        }
    }
}
