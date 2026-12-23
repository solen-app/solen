//! 崩溃日志落盘：应用发生未捕获 panic 时写入 `<data_dir>/crashes/solen-crash-<unix>-<pid>-<序号>.log`，
//! 对消息中的凭据片段做基础脱敏，并自动轮转保留最近 [`MAX_CRASH_LOGS`] 份。
//!
//! 写入失败只静默放弃，绝不在 panic hook 中引发二次 panic。

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// 最多保留多少份历史崩溃日志，避免长期积累占用磁盘。
const MAX_CRASH_LOGS: usize = 10;

/// 应用数据目录下的崩溃日志目录；启动初期可先注册已知便携目录，待完整解析数据目录后更新。
static CRASH_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// 注册或更新崩溃日志存放目录（`<data_dir>/crashes`）。
pub fn set_crash_dir(dir: PathBuf) {
    let mut slot = CRASH_DIR.lock().unwrap_or_else(PoisonError::into_inner);
    *slot = Some(dir);
}

/// 读取当前已注册的崩溃日志目录；在 panic hook 中使用 `try_lock`，避免锁竞争导致二次卡死。
fn current_crash_dir() -> (PathBuf, bool) {
    match CRASH_DIR.try_lock() {
        Ok(guard) => match guard.as_ref() {
            Some(dir) => (dir.clone(), true),
            None => (std::env::temp_dir(), false),
        },
        Err(_) => (std::env::temp_dir(), false),
    }
}

/// 将未捕获 panic 的脱敏报告写入崩溃日志目录（未注册目录时直接写入系统临时目录，不创建共享固定子目录），
/// 返回写入的文件路径；写入失败时返回 `None`。
pub fn write_crash_log(version: &str, info: &std::panic::PanicHookInfo<'_>) -> Option<PathBuf> {
    let (dir, prune) = current_crash_dir();
    let thread = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_owned();
    let location = info
        .location()
        .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
        .unwrap_or_else(|| "unknown".to_owned());
    let payload = info
        .payload()
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| info.payload().downcast_ref::<&str>().copied())
        .unwrap_or("non-string panic payload");
    let backtrace = std::backtrace::Backtrace::force_capture().to_string();
    write_crash_report(
        &dir, prune, version, &thread, &location, payload, &backtrace,
    )
}

/// 将导致无法打开界面窗口的致命启动错误脱敏落盘，返回写入的文件路径；写入失败时返回 `None`。
pub fn write_startup_error_log(version: &str, title: &str, detail: &str) -> Option<PathBuf> {
    let (dir, prune) = current_crash_dir();
    let thread = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_owned();
    let message = format!("{title}: {detail}");
    let backtrace = std::backtrace::Backtrace::force_capture().to_string();
    write_crash_report(
        &dir, prune, version, &thread, "startup", &message, &backtrace,
    )
}

/// 将已采集的崩溃信息格式化并写入 `dir`，按需清理超出上限的旧日志。
fn write_crash_report(
    dir: &Path,
    prune: bool,
    version: &str,
    thread: &str,
    location: &str,
    message: &str,
    backtrace: &str,
) -> Option<PathBuf> {
    fs::create_dir_all(dir).ok()?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let pid = std::process::id();
    let report = format_crash_report(now, pid, version, thread, location, message, backtrace);
    let (path, mut file) = create_crash_file(dir, now, pid)?;
    file.write_all(report.as_bytes()).ok()?;
    file.sync_all().ok()?;
    if prune {
        prune_old_logs(dir, MAX_CRASH_LOGS);
    }
    Some(path)
}

/// 以原子 `create_new` 循环创建不重名的崩溃日志文件，消除同秒并发 panic 的 TOCTOU 竞态。
/// 固定零填充时间戳、PID 与序号，确保字典序与创建先后严格一致。
fn create_crash_file(dir: &Path, unix_secs: u64, pid: u32) -> Option<(PathBuf, fs::File)> {
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    for seq in 0..1000u32 {
        let candidate = dir.join(format!("solen-crash-{unix_secs:010}-{pid:06}-{seq:03}.log"));
        match options.open(&candidate) {
            Ok(file) => return Some((candidate, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// 清理 `dir` 中超出 `keep` 份的较早崩溃日志文件（仅处理普通文件，跳过子目录）。
fn prune_old_logs(dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut logs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    (name.starts_with("solen-crash-") || name.starts_with("crash-"))
                        && name.ends_with(".log")
                })
        })
        .collect();
    if logs.len() <= keep {
        return;
    }
    logs.sort();
    let remove = logs.len().saturating_sub(keep);
    for old in logs.into_iter().take(remove) {
        let _removed = fs::remove_file(old);
    }
}

/// 生成崩溃报告文本，并对 `message` 做全向量敏感信息脱敏。
fn format_crash_report(
    unix_secs: u64,
    pid: u32,
    version: &str,
    thread: &str,
    location: &str,
    message: &str,
    backtrace: &str,
) -> String {
    let timestamp = format_utc(unix_secs);
    let safe_message = crate::redact::redact_text(message);
    let safe_backtrace = crate::redact::redact_text(backtrace);
    format!(
        "Solen Crash Report\n\
         time: {timestamp} (unix: {unix_secs})\n\
         version: {version}\n\
         platform: {}/{}\n\
         pid: {pid}\n\
         thread: {thread}\n\
         location: {location}\n\
         message: {safe_message}\n\n\
         backtrace:\n\
         {safe_backtrace}\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

/// 将 Unix 秒格式化为 `YYYY-MM-DDTHH:MM:SSZ`（UTC），不引入外部日期库。
pub(crate) fn format_utc(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Howard Hinnant 算法：自 1970-01-01 起的天数转公历年月日。
pub(crate) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_formatting_matches_known_timestamps() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(1_765_238_400), "2025-12-09T00:00:00Z");
        assert_eq!(format_utc(1_709_164_800), "2024-02-29T00:00:00Z");
    }

    #[test]
    fn sensitive_values_are_redacted_in_crash_messages() {
        let raw = "failed http://alice:s3cret@127.0.0.1:7890/path?token=abc123&x=1\n\
                   Authorization: Bearer super-secret-jwt\n\
                   Cookie: sid=xyz; a=1\n\
                   not_token=keep_me password=hunter2";
        let safe = crate::redact::redact_text(raw);
        assert!(!safe.contains("alice:s3cret"), "{safe}");
        assert!(
            safe.contains("http://<redacted>@127.0.0.1:7890/path"),
            "{safe}"
        );
        assert!(!safe.contains("abc123"), "{safe}");
        assert!(safe.contains("token=<redacted>&x=1"), "{safe}");
        assert!(!safe.contains("super-secret-jwt"), "{safe}");
        assert!(!safe.contains("sid=xyz"), "{safe}");
        assert!(safe.contains("not_token=keep_me"), "{safe}");
        assert!(!safe.contains("hunter2"), "{safe}");
    }

    #[test]
    fn crash_logs_write_and_prune_oldest_beyond_limit() {
        let dir = std::env::temp_dir().join(format!("solen-crash-test-{}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        // 预先放入 12 份旧日志、1 份无关文件与 1 个同名形态子目录
        for i in 0..12u32 {
            fs::write(
                dir.join(format!("solen-crash-00000000{i:02}-000001-000.log")),
                "old",
            )
            .unwrap();
        }
        fs::write(dir.join("keep.txt"), "unrelated").unwrap();
        fs::create_dir(dir.join("solen-crash-0000000099-000001-000.log")).unwrap();

        let written = write_crash_report(
            &dir,
            true,
            "0.6.1",
            "main",
            "src/main.rs:10:5",
            "boom https://u:p@example.com?token=secret",
            "frame 0",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(&written).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        let text = fs::read_to_string(&written).unwrap();
        assert!(text.contains("version: 0.6.1"), "{text}");
        assert!(text.contains("location: src/main.rs:10:5"), "{text}");
        assert!(text.contains("<redacted>@example.com"), "{text}");
        assert!(!text.contains("secret"), "{text}");

        // 同秒同 PID 连续创建递增序号且字典序由旧到新
        let (p0, _) = create_crash_file(&dir, 1_700_000_000, 42).unwrap();
        let (p1, _) = create_crash_file(&dir, 1_700_000_000, 42).unwrap();
        assert!(p0 < p1);
        prune_old_logs(&dir, MAX_CRASH_LOGS);

        let crash_files: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("solen-crash-") && name.ends_with(".log"))
            .collect();
        assert_eq!(crash_files.len(), MAX_CRASH_LOGS);
        assert!(dir.join("keep.txt").is_file());
        assert!(
            dir.join("solen-crash-0000000099-000001-000.log").is_dir(),
            "子目录不应被计入或删除"
        );
        // 最早的旧日志应被清理
        assert!(!dir.join("solen-crash-0000000000-000001-000.log").exists());
        assert!(!dir.join("solen-crash-0000000001-000001-000.log").exists());
        assert!(!dir.join("solen-crash-0000000002-000001-000.log").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn set_crash_dir_updates_target_and_writes_redacted_startup_error() {
        static TEST_LOCK: Mutex<()> = Mutex::new(());
        struct ResetCrashDir;
        impl Drop for ResetCrashDir {
            fn drop(&mut self) {
                let mut slot = CRASH_DIR.lock().unwrap_or_else(PoisonError::into_inner);
                *slot = None;
            }
        }
        let _serial = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let _reset = ResetCrashDir;
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        set_crash_dir(dir1.path().to_path_buf());
        set_crash_dir(dir2.path().to_path_buf());
        let written =
            write_startup_error_log("0.7.10", "启动失败", "DirectX 初始化失败 token=topsecret")
                .unwrap();
        assert_eq!(written.parent(), Some(dir2.path()));
        let text = fs::read_to_string(&written).unwrap();
        assert!(text.contains("location: startup"), "{text}");
        assert!(text.contains("DirectX 初始化失败"), "{text}");
        assert!(!text.contains("topsecret"), "{text}");
    }
}
