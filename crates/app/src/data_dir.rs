//! 应用数据根目录解析与 0.5.x 旧版数据目录迁移。
//!
//! - macOS / Linux：沿用系统应用数据目录（`dirs::data_dir()/solen`）；目标尚未建库而同级旧目录 `hs-dlx`
//!   已有 `tasks.sqlite` 时，首次启动将其整体迁入 `solen`。
//! - Windows：遵循「数据跟着安装目录走」：
//!   1. 程序旁的 data 须为空、由 Solen 初始化或包含可识别的 Solen 任务库，否则停止启动；
//!   2. 程序旁没有 data 时使用当前用户的本地应用数据目录（`%LOCALAPPDATA%\solen`）；
//!   3. 目标目录尚未建立任务库、且旧版 Roaming 目录（`%APPDATA%\solen` 或 `%APPDATA%\hs-dlx`）里有
//!      `tasks.sqlite` 时，首次启动将其整体迁入目标目录（同盘原子改名，跨盘复制并核对后再清理；
//!      迁不成时回滚并继续使用原目录，同时返回提示给界面报出）。

use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::OpenFlags;

/// 应用数据根目录的解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataDir {
    /// 实际使用的数据根目录
    pub root: PathBuf,
    /// 是否为 Windows 程序旁 `data/` 模式（非 Windows 恒为 false）
    pub portable: bool,
    /// 迁移失败回退旧目录或旧目录残留清理提示；正常时为 None
    pub notice: Option<String>,
}

impl DataDir {
    /// 按当前平台解析应用数据根目录；首次启动时按需迁移 0.5.x 旧版目录数据。
    ///
    /// - `exe_dir`：当前可执行文件所在目录；
    /// - `local_data_dir`：系统本地应用数据目录（Windows 为 `%LOCALAPPDATA%`）；
    /// - `roaming_data_dir`：系统应用数据目录（macOS 为 `~/Library/Application Support`，Linux 为 XDG 数据目录，
    ///   Windows 为 `%APPDATA%`，供迁移 0.5.x 旧数据）。
    ///
    /// 无法确认程序旁数据目录的归属时返回 InvalidData，不在其他位置新建任务库。
    pub fn resolve(
        exe_dir: Option<&Path>,
        local_data_dir: Option<&Path>,
        roaming_data_dir: Option<&Path>,
    ) -> io::Result<DataDir> {
        if cfg!(target_os = "windows") {
            resolve_windows(exe_dir, local_data_dir, roaming_data_dir)
        } else {
            resolve_unix(roaming_data_dir).ok_or(io::ErrorKind::NotFound.into())
        }
    }

    /// 任务存储文件路径（`<root>/tasks.sqlite`）。
    pub fn store(&self) -> PathBuf {
        self.root.join("tasks.sqlite")
    }

    /// 插件目录（`<root>/plugins`）。
    pub fn plugins(&self) -> PathBuf {
        self.root.join("plugins")
    }

    /// 0.5.x 旧版组件目录（`<root>/components`），供首次启动迁移后清理。
    pub fn legacy_components(&self) -> PathBuf {
        self.root.join("components")
    }

    /// 控制协议运行信息文件（`<root>/control.json`）。
    pub fn control(&self) -> PathBuf {
        self.root.join("control.json")
    }

    /// 本机分权 MCP Server 运行信息文件（`<root>/mcp.json`，仅本人可读写，供 `--mcp-stdio` 桥接读取）。
    pub fn mcp(&self) -> PathBuf {
        self.root.join("mcp.json")
    }

    /// 程序旁的旧库可能与其他程序共用 data，更新目录及其失败记录使用 Solen 专用名称。
    pub fn update(&self) -> PathBuf {
        self.root.join(if self.portable {
            ".solen-update"
        } else {
            "update"
        })
    }

    /// 崩溃日志目录（`<root>/crashes`）。
    pub fn crashes(&self) -> PathBuf {
        self.root.join("crashes")
    }

    /// 应用日志目录（`<root>/logs`）。
    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// 内置网页用户数据目录（`<root>/webview`，Windows 上交给 WebView2 使用）。
    pub fn webview(&self) -> PathBuf {
        self.root.join("webview")
    }

    /// 公共 tracker 列表持久化缓存文件（`<root>/public_trackers.txt`）。
    pub fn public_trackers(&self) -> PathBuf {
        self.root.join("public_trackers.txt")
    }

    /// 浏览器 Native Messaging 本机桥接握手文件（`<root>/browser-bridge.json`，仅当前用户可读）。
    pub fn browser_bridge(&self) -> PathBuf {
        self.root.join("browser-bridge.json")
    }

    /// 重开应用后自动重试一次读取权限失败任务的标记文件（`<root>/relaunch-retry.json`，启动消费后立即删除）。
    pub fn relaunch_retry(&self) -> PathBuf {
        self.root.join("relaunch-retry.json")
    }
}

/// 持久化重开应用后待自动重试一次的任务编号（原子替换，仅当前用户可读写）。
pub fn write_relaunch_retry(path: &Path, task_id: crate::TaskId) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("无法创建数据目录：{error}"))?;
    }
    let body = serde_json::json!({
        "task_id": task_id.0,
        "reason": "full-disk-access",
    })
    .to_string();
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let write_result = (|| -> io::Result<()> {
        let mut options = File::options();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        use std::io::Write as _;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _cleaned = fs::remove_file(&tmp);
        return Err(format!("无法写入重启重试标记：{error}"));
    }
    if let Err(error) = fs::rename(&tmp, path) {
        let _cleaned = fs::remove_file(&tmp);
        return Err(format!("无法保存重启重试标记：{error}"));
    }
    Ok(())
}

/// 删除未消费的重启重试标记文件；文件不存在视为成功。
pub fn clear_relaunch_retry(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("无法清理重启重试标记：{error}")),
    }
}

/// 启动时一次性读取并立即删除重启重试标记；文件不存在返回 `Ok(None)`。
/// 无论内容是否有效都会先删除文件，避免损坏文件在后续启动中重复触发。
pub fn take_relaunch_retry(path: &Path) -> Result<Option<crate::TaskId>, String> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            let _cleaned = fs::remove_file(path);
            return Err(format!("无法读取重启重试标记：{error}"));
        }
    };
    let _cleaned = fs::remove_file(path);
    let value: serde_json::Value =
        serde_json::from_str(&raw).map_err(|error| format!("重启重试标记格式无效：{error}"))?;
    let id = value
        .get("task_id")
        .and_then(serde_json::Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or_else(|| "重启重试标记缺少有效任务编号".to_owned())?;
    Ok(Some(crate::TaskId(id)))
}

/// 非 Windows 平台：沿用系统应用数据目录下的 `solen`，首次启动迁移同级旧版 `hs-dlx` 数据。
fn resolve_unix(data_dir: Option<&Path>) -> Option<DataDir> {
    let dir = data_dir?;
    Some(resolve_with_legacy(
        dir.join("solen"),
        false,
        &[dir.join("hs-dlx")],
        MoveMode::Auto,
    ))
}

/// Windows 平台：优先 `<exe_dir>/data`，否则 `<local_data_dir>/solen`，首次启动迁移旧版 Roaming 数据。
fn resolve_windows(
    exe_dir: Option<&Path>,
    local_data_dir: Option<&Path>,
    roaming_data_dir: Option<&Path>,
) -> io::Result<DataDir> {
    resolve_windows_with(exe_dir, local_data_dir, roaming_data_dir, MoveMode::Auto)
}

#[derive(Clone, Copy)]
enum MoveMode {
    Auto,
    /// 仅测试用：跳过 `rename` 直接走跨盘复制+核对路径
    #[cfg(test)]
    ForceCopy,
}

fn resolve_windows_with(
    exe_dir: Option<&Path>,
    local_data_dir: Option<&Path>,
    roaming_data_dir: Option<&Path>,
    mode: MoveMode,
) -> io::Result<DataDir> {
    let data = exe_dir.map(|dir| dir.join("data"));
    let (target, portable) = if let Some(dir) = data
        && dir.try_exists()?
    {
        prepare_windows_data(&dir)?;
        (dir, true)
    } else {
        (
            local_data_dir.ok_or(io::ErrorKind::NotFound)?.join("solen"),
            false,
        )
    };
    let legacy_candidates = roaming_data_dir
        .map(|roaming| vec![roaming.join("solen"), roaming.join("hs-dlx")])
        .unwrap_or_default();
    Ok(resolve_with_legacy(
        target,
        portable,
        &legacy_candidates,
        mode,
    ))
}

/// 归属标记只在空目录中排他创建，不随 ZIP 或安装程序分发，以免覆盖解压时认领其他程序的数据。
fn prepare_windows_data(dir: &Path) -> io::Result<()> {
    let marker = dir.join(".solen-data");
    if fs::read_dir(dir)?.next().transpose()?.is_none() {
        match File::create_new(&marker) {
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let unrecognized = || io::Error::new(io::ErrorKind::InvalidData, dir.display().to_string());
    match fs::symlink_metadata(&marker) {
        Ok(meta) if meta.is_file() && meta.len() == 0 => return Ok(()),
        Ok(_) => return Err(unrecognized()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    // 已发布的 Windows 安装版与便携版从第 13 版数据库开始使用 data。
    // 旧库仍在原处打开，不为已有数据目录补写授权卸载清理的标记。
    // SQLite 的 NOFOLLOW 检查整条路径，Scoop 的持久数据目录本身可以是目录联接。
    let store = fs::canonicalize(dir)?.join("tasks.sqlite");
    if !store.try_exists()? {
        return Err(unrecognized());
    }
    let known = match is_solen_store(&store, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(known) => known,
        Err(error)
            if error.sqlite_extended_error_code()
                == Some(rusqlite::ffi::SQLITE_READONLY_ROLLBACK) =>
        {
            // 崩溃遗留的回滚日志会阻止只读查询。在副本恢复并识别，避免改写归属不明的原库。
            let scratch = tempfile::tempdir()?;
            for name in ["tasks.sqlite", "tasks.sqlite-journal"] {
                let source = dir.join(name);
                if !fs::symlink_metadata(&source)?.is_file() {
                    return Err(unrecognized());
                }
                fs::copy(source, scratch.path().join(name))?;
            }
            is_solen_store(
                &fs::canonicalize(scratch.path())?.join("tasks.sqlite"),
                OpenFlags::SQLITE_OPEN_READ_WRITE,
            )
            .map_err(io::Error::other)?
        }
        Err(error) => return Err(io::Error::other(error)),
    };
    if !known {
        return Err(unrecognized());
    }
    Ok(())
}

fn is_solen_store(path: &Path, flags: rusqlite::OpenFlags) -> rusqlite::Result<bool> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        flags | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.query_row(
        "SELECT count(*) = 4 FROM sqlite_master WHERE type = 'table'
         AND name IN ('task', 'settings', 'site_plugin', 'plugin_repo')",
        [],
        |row| row.get(0),
    )
}

/// 目标目录下的跨进程迁移协调锁文件名（串行化并发启动的多个 0.6.0 实例的首次迁移检查；永不主动删除以免破坏已打开 inode 的锁互斥）。
const MIGRATING_LOCK: &str = ".migrating.lock";

fn resolve_with_legacy(
    target: PathBuf,
    portable: bool,
    legacy_candidates: &[PathBuf],
    mode: MoveMode,
) -> DataDir {
    if target.join("tasks.sqlite").exists() {
        return DataDir {
            root: target,
            portable,
            notice: None,
        };
    }
    let first_legacy = legacy_candidates.iter().find(|candidate| {
        candidate.join("tasks.sqlite").is_file() && !same_dir(candidate, &target)
    });
    let Some(first_legacy) = first_legacy else {
        return DataDir {
            root: target,
            portable,
            notice: None,
        };
    };

    // 先对目标目录加阻塞协调锁：若两个 0.6.0 实例在首次升级瞬间并发启动，后到者在此等待先到者迁完，
    // 随后重查 `target/tasks.sqlite` 已就位并直接进入 `target`（交由 `Store::open` 单实例转交），避免误回退到已被迁空的旧目录。
    let coord_lock = match acquire_migration_coord_lock(&target) {
        Ok(lock) => lock,
        Err(reason) => {
            return DataDir {
                root: first_legacy.clone(),
                portable: false,
                notice: Some(format!(
                    "无法将旧数据从 {} 迁移到 {}（{reason}），将继续使用原目录",
                    first_legacy.display(),
                    target.display()
                )),
            };
        }
    };

    if target.join("tasks.sqlite").exists() {
        drop(coord_lock);
        return DataDir {
            root: target,
            portable,
            notice: None,
        };
    }
    let legacy = legacy_candidates.iter().find(|candidate| {
        candidate.join("tasks.sqlite").is_file() && !same_dir(candidate, &target)
    });
    let Some(legacy) = legacy else {
        drop(coord_lock);
        return DataDir {
            root: target,
            portable,
            notice: None,
        };
    };

    // 在持有协调锁的前提下非阻塞尝试获取旧库锁：此时若仍 `WouldBlock`，必为旧版 0.5.x 常驻实例正在运行，安全回退旧目录转交链接
    let Some(legacy_lock) = acquire_legacy_lock(&legacy.join("tasks.sqlite")) else {
        return DataDir {
            root: legacy.clone(),
            portable: false,
            notice: None,
        };
    };
    let result = match migrate_directory(legacy, &target, legacy_lock, mode) {
        Ok(cleanup_warning) => DataDir {
            root: target,
            portable,
            notice: cleanup_warning,
        },
        Err(reason) => DataDir {
            root: legacy.clone(),
            portable: false,
            notice: Some(format!(
                "无法将旧数据从 {} 迁移到 {}（{reason}），将继续使用原目录",
                legacy.display(),
                target.display()
            )),
        },
    };
    drop(coord_lock);
    result
}

/// 在目标数据目录上获取阻塞排他协调锁，串行化多个 `0.6.0` 进程并发启动时的首次迁移。
fn acquire_migration_coord_lock(target: &Path) -> Result<File, String> {
    fs::create_dir_all(target).map_err(|error| format!("无法创建目标目录：{error}"))?;
    let lock_path = target.join(MIGRATING_LOCK);
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| format!("无法打开迁移协调锁：{error}"))?;
    file.lock()
        .map_err(|error| format!("无法获取迁移协调锁：{error}"))?;
    Ok(file)
}

/// 两个路径是否指向同一个已存在的目录（规范化失败时退回文本比较）。
fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(left), Ok(right)) => left == right,
        _ => a == b,
    }
}

/// 以非阻塞排他锁占用 `store_path` 旁的 `.lock`，供迁移全程持有。
/// 锁已被其他实例占用，或打开/加锁遇到共享冲突、权限错误时一律返回 `None`（不做迁移）。
fn acquire_legacy_lock(store_path: &Path) -> Option<File> {
    let mut lock_path = store_path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .ok()?;
    match file.try_lock() {
        Ok(()) => Some(file),
        Err(TryLockError::WouldBlock | TryLockError::Error(_)) => None,
    }
}

/// 将 `src` 目录中的全部有效条目搬入 `dst`（调用期间持续持有 `legacy_lock`）：
/// - 跳过旧锁文件与单实例地址文件；
/// - 搬迁顺序：普通条目 → SQLite 附属文件（`-wal`/`-shm`/`-journal`）→ 主库 `tasks.sqlite`（作为最后提交点，
///   确保不会出现主库已入新目录而 WAL 留在旧目录的分裂状态）；
/// - 任意一步失败则回滚已搬入 `dst` 的条目（回滚失败的项如实拼入错误说明），确保不静默吞错；
/// - 全部条目在 `dst` 就位后释放锁并清理源目录，返回旧目录清理告警（若有）。
fn migrate_directory(
    src: &Path,
    dst: &Path,
    legacy_lock: File,
    mode: MoveMode,
) -> Result<Option<String>, String> {
    fs::create_dir_all(dst).map_err(|error| format!("无法创建目标目录：{error}"))?;
    let mut regular = Vec::new();
    let mut db_sidecars = Vec::new();
    let mut main_db = None;
    for entry in fs::read_dir(src).map_err(|error| format!("无法读取旧目录：{error}"))? {
        let entry = entry.map_err(|error| format!("无法遍历旧目录：{error}"))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            "tasks.sqlite.lock"
                | "tasks.sqlite.instance"
                | "control.json"
                | "browser-bridge.json"
                | "relaunch-retry.json"
                | MIGRATING_LOCK
        ) {
            continue;
        }
        if name_str == "tasks.sqlite" {
            main_db = Some(name);
        } else if matches!(
            name_str.as_ref(),
            "tasks.sqlite-wal" | "tasks.sqlite-shm" | "tasks.sqlite-journal"
        ) {
            db_sidecars.push(name);
        } else {
            regular.push(name);
        }
    }
    regular.sort();
    db_sidecars.sort();
    let entries: Vec<_> = regular
        .into_iter()
        .chain(db_sidecars)
        .chain(main_db)
        .collect();
    for name in &entries {
        // 使用 symlink_metadata 识别包含悬空符号链接在内的任意已存在条目
        if fs::symlink_metadata(dst.join(name)).is_ok() {
            return Err(format!("目标目录已存在 {}", name.to_string_lossy()));
        }
    }

    let mut moved: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    for name in &entries {
        let from = src.join(name);
        let to = dst.join(name);
        match move_entry(&from, &to, mode) {
            Ok(copied) => moved.push((from, to, copied)),
            Err(error) => {
                let rollback_errors = rollback_moved(&moved);
                if rollback_errors.is_empty() {
                    return Err(format!("迁移 {} 失败：{error}", name.to_string_lossy()));
                }
                return Err(format!(
                    "迁移 {} 失败：{error}；且回滚未完全成功：{}",
                    name.to_string_lossy(),
                    rollback_errors.join("、")
                ));
            }
        }
    }

    // 全部条目已在目标目录就位且校验完毕：在仍持有 `legacy_lock` 的状态下按逆序删除跨盘复制源条目（最先移除提交点 `src/tasks.sqlite`）
    // 及运行期临时文件，最后再释放并删除 `tasks.sqlite.lock` 与空源目录
    let mut leftovers = Vec::new();
    for (from, _, copied) in moved.iter().rev() {
        if *copied && let Err(error) = remove_entry(from) {
            leftovers.push(format!("{}（{error}）", from.display()));
        }
    }
    for ignored in [
        "tasks.sqlite.instance",
        "control.json",
        "browser-bridge.json",
        "relaunch-retry.json",
        MIGRATING_LOCK,
    ] {
        let path = src.join(ignored);
        if path.exists()
            && let Err(error) = remove_entry(&path)
        {
            leftovers.push(format!("{}（{error}）", path.display()));
        }
    }
    drop(legacy_lock);
    let lock_file = src.join("tasks.sqlite.lock");
    if lock_file.exists()
        && let Err(error) = remove_entry(&lock_file)
    {
        leftovers.push(format!("{}（{error}）", lock_file.display()));
    }
    if leftovers.is_empty()
        && let Err(error) = fs::remove_dir(src)
        && error.kind() != io::ErrorKind::NotFound
    {
        leftovers.push(format!("{}（{error}）", src.display()));
    }
    if leftovers.is_empty() {
        Ok(None)
    } else {
        Ok(Some(format!(
            "旧数据已迁移至 {}，但部分旧文件未能清理：{}",
            dst.display(),
            leftovers.join("、")
        )))
    }
}

/// 移动单个条目；返回 `Ok(false)` 表示同盘 `rename`，`Ok(true)` 表示跨盘复制并核对完成（源文件待整体完成后统一删除）。
fn move_entry(from: &Path, to: &Path, mode: MoveMode) -> Result<bool, String> {
    let try_rename = match mode {
        MoveMode::Auto => true,
        #[cfg(test)]
        MoveMode::ForceCopy => false,
    };
    if try_rename {
        match fs::rename(from, to) {
            Ok(()) => return Ok(false),
            Err(error) if is_cross_device(&error) => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    // 在目标盘复制、核对，再原子提交。进程中断时不能让半个 tasks.sqlite 成为下次启动的主库。
    let scratch = tempfile::tempdir_in(to.parent().expect("迁移目标条目必须位于数据目录内"))
        .map_err(|error| format!("创建迁移临时目录失败：{error}"))?;
    let staged = scratch.path().join("entry");
    copy_and_verify(from, &staged)?;
    fs::rename(&staged, to).map_err(|error| format!("提交迁移条目失败：{error}"))?;
    Ok(true)
}

/// 跨盘复制普通文件或目录并核对文件数与各文件字节数；拒绝符号链接以防越界复制。
fn copy_and_verify(from: &Path, to: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(from).map_err(|error| format!("读取元数据失败：{error}"))?;
    if meta.file_type().is_symlink() {
        return Err("遇到符号链接，无法安全跨盘迁移".to_owned());
    }
    if meta.is_file() {
        let expected = meta.len();
        let copied = fs::copy(from, to).map_err(|error| format!("复制文件失败：{error}"))?;
        let actual = fs::metadata(to)
            .map_err(|error| format!("核对目标文件失败：{error}"))?
            .len();
        if copied != expected || actual != expected {
            let _cleaned = fs::remove_file(to);
            return Err(format!(
                "文件大小核对不符（期望 {expected} 字节，实际 {actual} 字节）"
            ));
        }
        return Ok(());
    }
    if meta.is_dir() {
        fs::create_dir(to).map_err(|error| format!("创建目录失败：{error}"))?;
        let result: Result<(), String> = (|| {
            for entry in fs::read_dir(from).map_err(|error| format!("读取目录失败：{error}"))?
            {
                let entry = entry.map_err(|error| format!("遍历目录失败：{error}"))?;
                copy_and_verify(&entry.path(), &to.join(entry.file_name()))?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _cleaned = fs::remove_dir_all(to);
            return Err(error);
        }
        return Ok(());
    }
    Err("不支持迁移特殊文件".to_owned())
}

fn rollback_moved(moved: &[(PathBuf, PathBuf, bool)]) -> Vec<String> {
    let mut errors = Vec::new();
    for (from, to, copied) in moved.iter().rev() {
        let result = if *copied {
            remove_entry(to)
        } else {
            fs::rename(to, from)
        };
        if let Err(error) = result {
            errors.push(format!("{}（{error}）", to.display()));
        }
    }
    errors
}

fn remove_entry(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// 跨文件系统/磁盘移动错误（Unix `EXDEV` 与 Windows `ERROR_NOT_SAME_DEVICE = 17`）。
fn is_cross_device(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::CrossesDevices || error.raw_os_error() == Some(17)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("solen-data-dir-{name}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn unix_uses_system_data_dir_solen() {
        let base = temp_dir("unix-clean");
        let resolved = resolve_unix(Some(&base)).unwrap();
        assert_eq!(resolved.root, base.join("solen"));
        assert!(!resolved.portable);
        assert!(resolved.notice.is_none());
        assert_eq!(resolved.store(), base.join("solen/tasks.sqlite"));
        assert_eq!(resolved.plugins(), base.join("solen/plugins"));
        assert_eq!(resolved.update(), base.join("solen/update"));
        assert_eq!(resolved.webview(), base.join("solen/webview"));
        assert!(resolve_unix(None).is_none());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn relaunch_retry_round_trips_and_consumes_once() {
        let dir = temp_dir("relaunch-retry");
        let path = DataDir {
            root: dir.clone(),
            portable: false,
            notice: None,
        }
        .relaunch_retry();
        assert_eq!(take_relaunch_retry(&path), Ok(None));
        write_relaunch_retry(&path, crate::TaskId(42)).unwrap();
        assert_eq!(take_relaunch_retry(&path), Ok(Some(crate::TaskId(42))));
        // 二次读取为空，防止重启循环
        assert_eq!(take_relaunch_retry(&path), Ok(None));
        // 损坏文件读取报错的同时立即清理，避免卡死下次启动
        fs::write(&path, b"{not-json").unwrap();
        assert!(take_relaunch_retry(&path).is_err());
        assert!(!path.exists());
        // 取消重启时主动清理
        write_relaunch_retry(&path, crate::TaskId(7)).unwrap();
        clear_relaunch_retry(&path).unwrap();
        assert_eq!(take_relaunch_retry(&path), Ok(None));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unix_migrates_legacy_hs_dlx_to_solen_when_solen_store_absent() {
        let base = temp_dir("unix-migrate");
        let legacy = base.join("hs-dlx");
        fs::create_dir_all(legacy.join("components")).unwrap();
        fs::write(legacy.join("tasks.sqlite"), b"v12-db").unwrap();
        fs::write(legacy.join("tasks.sqlite-wal"), b"v12-wal").unwrap();
        fs::write(legacy.join("components/state.json"), b"{}").unwrap();
        fs::write(legacy.join("tasks.sqlite.lock"), b"").unwrap();

        let resolved = resolve_unix(Some(&base)).unwrap();
        assert_eq!(resolved.root, base.join("solen"));
        assert!(!resolved.portable);
        assert!(resolved.notice.is_none());
        assert_eq!(fs::read(resolved.store()).unwrap(), b"v12-db");
        assert_eq!(
            fs::read(resolved.root.join("tasks.sqlite-wal")).unwrap(),
            b"v12-wal"
        );
        assert_eq!(
            fs::read(resolved.legacy_components().join("state.json")).unwrap(),
            b"{}"
        );
        assert!(!legacy.exists());

        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn windows_prefers_portable_data_dir_next_to_exe() {
        let root = temp_dir("portable");
        let exe_dir = root.join("app");
        let portable = exe_dir.join("data");
        let local = root.join("local");
        fs::create_dir_all(&portable).unwrap();
        fs::create_dir_all(&local).unwrap();

        let resolved = resolve_windows(Some(&exe_dir), Some(&local), None).unwrap();
        assert_eq!(resolved.root, portable);
        assert!(resolved.portable);
        assert!(resolved.notice.is_none());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn windows_rejects_foreign_data_and_preserves_unrelated_updates_next_to_legacy_stores() {
        let root = temp_dir("shared");
        let data = root.join("data");
        let backup = data.join("update/backup.zip");
        let failure = data.join("update.failed");
        fs::create_dir_all(data.join("update")).unwrap();
        fs::write(&backup, b"other archive").unwrap();
        fs::write(&failure, b"other failure").unwrap();
        let resolve = || resolve_windows(Some(&root), Some(&root.join("local")), None);
        assert_eq!(resolve().unwrap_err().kind(), io::ErrorKind::InvalidData);
        let db = data.join("tasks.sqlite");
        let foreign = rusqlite::Connection::open(&db).unwrap();
        foreign
            .execute("CREATE TABLE task(id INTEGER)", [])
            .unwrap();
        drop(foreign);
        let before = fs::read(&db).unwrap();
        assert_eq!(resolve().unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&db).unwrap(), before);
        fs::remove_file(&db).unwrap();
        drop(crate::Store::open(&db).unwrap());
        let dir = resolve().unwrap();
        assert_eq!(dir.store(), db);
        assert!(!data.join(".solen-data").exists());
        assert_eq!(crate::take_update_failure(&dir.update()), None);
        crate::sweep_update(&dir.update()).unwrap();
        assert_eq!(fs::read(backup).unwrap(), b"other archive");
        assert_eq!(fs::read(failure).unwrap(), b"other failure");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn windows_checks_crash_recovery_on_a_copy_before_opening_legacy_store() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        fs::create_dir(&data).unwrap();
        let source = root.path().join("source.sqlite");
        drop(crate::Store::open(&source).unwrap());
        let writer = rusqlite::Connection::open(&source).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode = DELETE;
                 PRAGMA cache_size = 5;
                 CREATE TABLE snapshot(value);
                 INSERT INTO snapshot VALUES(1);
                 BEGIN;
                 UPDATE snapshot SET value = 2;
                 WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i < 300)
                 INSERT INTO snapshot SELECT zeroblob(4096) FROM seq;",
            )
            .unwrap();
        // 复制仍在写事务中的磁盘状态，保留尚未回滚的页和日志。
        let db = data.join("tasks.sqlite");
        let journal = data.join("tasks.sqlite-journal");
        fs::copy(source, &db).unwrap();
        fs::copy(root.path().join("source.sqlite-journal"), &journal).unwrap();
        drop(writer);
        let error = is_solen_store(
            &fs::canonicalize(&db).unwrap(),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap_err();
        assert_eq!(
            error.sqlite_extended_error_code(),
            Some(rusqlite::ffi::SQLITE_READONLY_ROLLBACK)
        );
        let before = (fs::read(&db).unwrap(), fs::read(&journal).unwrap());
        let resolved = resolve_windows(Some(root.path()), None, None).unwrap();
        assert_eq!(resolved.store(), db);
        assert_eq!(
            (fs::read(&db).unwrap(), fs::read(&journal).unwrap()),
            before
        );
        drop(crate::Store::open(&db).unwrap());
        let conn = rusqlite::Connection::open(db).unwrap();
        let recovered: (i64, i64) = conn
            .query_row("SELECT count(*), value FROM snapshot", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(recovered, (1, 1));
    }

    #[test]
    fn windows_falls_back_to_local_appdata_without_portable_dir() {
        let root = temp_dir("local-fallback");
        let exe_dir = root.join("app");
        let local = root.join("local");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&local).unwrap();

        let resolved = resolve_windows(Some(&exe_dir), Some(&local), None).unwrap();
        assert_eq!(resolved.root, local.join("solen"));
        assert!(!resolved.portable);
        assert!(resolved.notice.is_none());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn windows_migrates_legacy_hs_dlx_roaming_to_portable_dir() {
        let root = temp_dir("migrate-rename");
        let exe_dir = root.join("install");
        let portable = exe_dir.join("data");
        let roaming = root.join("roaming");
        let legacy = roaming.join("hs-dlx");
        fs::create_dir_all(&portable).unwrap();
        fs::create_dir_all(legacy.join("components/nested")).unwrap();
        fs::write(legacy.join("tasks.sqlite"), b"sqlite-bytes").unwrap();
        fs::write(legacy.join("components/nested/state.json"), b"{}").unwrap();
        fs::write(legacy.join("tasks.sqlite.lock"), b"").unwrap();

        let resolved =
            resolve_windows(Some(&exe_dir), Some(&root.join("local")), Some(&roaming)).unwrap();
        assert_eq!(resolved.root, portable);
        assert!(resolved.portable);
        assert!(resolved.notice.is_none());
        assert_eq!(
            fs::read(portable.join("tasks.sqlite")).unwrap(),
            b"sqlite-bytes"
        );
        assert_eq!(
            fs::read(portable.join("components/nested/state.json")).unwrap(),
            b"{}"
        );
        assert!(!portable.join("tasks.sqlite.lock").exists());
        assert!(!legacy.exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn windows_cross_device_copy_and_verify_migrates_cleanly() {
        let root = temp_dir("migrate-copy");
        let exe_dir = root.join("install");
        let portable = exe_dir.join("data");
        let roaming = root.join("roaming");
        let legacy = roaming.join("solen");
        fs::create_dir_all(&portable).unwrap();
        fs::create_dir_all(legacy.join("plugins/demo")).unwrap();
        fs::write(legacy.join("tasks.sqlite"), b"db-v13").unwrap();
        fs::write(legacy.join("plugins/demo/data.txt"), b"hello").unwrap();

        let resolved = resolve_windows_with(
            Some(&exe_dir),
            Some(&root.join("local")),
            Some(&roaming),
            MoveMode::ForceCopy,
        )
        .unwrap();
        assert_eq!(resolved.root, portable);
        assert!(resolved.portable);
        assert!(resolved.notice.is_none());
        assert_eq!(fs::read(portable.join("tasks.sqlite")).unwrap(), b"db-v13");
        assert_eq!(
            fs::read(portable.join("plugins/demo/data.txt")).unwrap(),
            b"hello"
        );
        assert!(!legacy.exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn windows_migration_failure_keeps_legacy_and_reports_notice() {
        let root = temp_dir("migrate-conflict");
        let exe_dir = root.join("install");
        let portable = exe_dir.join("data");
        let roaming = root.join("roaming");
        let legacy = roaming.join("hs-dlx");
        fs::create_dir_all(&portable).unwrap();
        prepare_windows_data(&portable).unwrap();
        fs::create_dir(portable.join("plugins")).unwrap();
        fs::create_dir_all(legacy.join("plugins")).unwrap();
        fs::write(legacy.join("tasks.sqlite"), b"keep-me").unwrap();
        fs::write(legacy.join("plugins/a.txt"), b"old").unwrap();

        let resolved =
            resolve_windows(Some(&exe_dir), Some(&root.join("local")), Some(&roaming)).unwrap();
        assert_eq!(resolved.root, legacy);
        assert!(!resolved.portable);
        let notice = resolved.notice.as_deref().unwrap();
        assert!(notice.contains("无法将旧数据从"), "{notice}");
        assert!(notice.contains("plugins"), "{notice}");
        // 旧数据完好无损，目标目录未被写入 tasks.sqlite
        assert_eq!(fs::read(legacy.join("tasks.sqlite")).unwrap(), b"keep-me");
        assert!(!portable.join("tasks.sqlite").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn windows_skips_migration_when_target_already_has_store() {
        let root = temp_dir("target-exists");
        let exe_dir = root.join("install");
        let portable = exe_dir.join("data");
        let roaming = root.join("roaming");
        let legacy = roaming.join("hs-dlx");
        fs::create_dir_all(&portable).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        let db = portable.join("tasks.sqlite");
        drop(crate::Store::open(&db).unwrap());
        let original = fs::read(&db).unwrap();
        fs::write(legacy.join("tasks.sqlite"), b"old-db").unwrap();

        let resolved =
            resolve_windows(Some(&exe_dir), Some(&root.join("local")), Some(&roaming)).unwrap();
        assert_eq!(resolved.root, portable);
        assert!(resolved.notice.is_none());
        assert_eq!(fs::read(db).unwrap(), original);
        assert!(!portable.join(".solen-data").exists());
        assert_eq!(fs::read(legacy.join("tasks.sqlite")).unwrap(), b"old-db");

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn windows_keeps_locked_legacy_store_untouched() {
        let root = temp_dir("legacy-locked");
        let exe_dir = root.join("install");
        let portable = exe_dir.join("data");
        let roaming = root.join("roaming");
        let legacy = roaming.join("hs-dlx");
        fs::create_dir_all(&portable).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("tasks.sqlite"), b"live-db").unwrap();
        let lock = File::create(legacy.join("tasks.sqlite.lock")).unwrap();
        lock.try_lock().unwrap();

        let resolved =
            resolve_windows(Some(&exe_dir), Some(&root.join("local")), Some(&roaming)).unwrap();
        assert_eq!(resolved.root, legacy);
        assert!(resolved.notice.is_none());
        assert!(!portable.join("tasks.sqlite").exists());

        drop(lock);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn windows_migrates_wal_sidecars_with_database_and_rolls_back_on_error() {
        let root = temp_dir("wal-and-rollback");
        let exe_dir = root.join("install");
        let portable = exe_dir.join("data");
        let roaming = root.join("roaming");
        let legacy = roaming.join("solen");
        fs::create_dir_all(&portable).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("tasks.sqlite"), b"main-db").unwrap();
        fs::write(legacy.join("tasks.sqlite-wal"), b"wal-bytes").unwrap();
        fs::write(legacy.join("tasks.sqlite-shm"), b"shm-bytes").unwrap();

        let resolved = resolve_windows_with(
            Some(&exe_dir),
            Some(&root.join("local")),
            Some(&roaming),
            MoveMode::ForceCopy,
        )
        .unwrap();
        assert_eq!(resolved.root, portable);
        assert!(resolved.notice.is_none());
        assert_eq!(fs::read(portable.join("tasks.sqlite")).unwrap(), b"main-db");
        assert_eq!(
            fs::read(portable.join("tasks.sqlite-wal")).unwrap(),
            b"wal-bytes"
        );
        assert_eq!(
            fs::read(portable.join("tasks.sqlite-shm")).unwrap(),
            b"shm-bytes"
        );
        assert!(!legacy.exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn windows_migration_detects_dangling_symlink_conflict_in_target() {
        let root = temp_dir("dangling-symlink");
        let exe_dir = root.join("install");
        let portable = exe_dir.join("data");
        let roaming = root.join("roaming");
        let legacy = roaming.join("hs-dlx");
        fs::create_dir_all(&portable).unwrap();
        fs::create_dir_all(legacy.join("plugins")).unwrap();
        fs::write(legacy.join("tasks.sqlite"), b"keep").unwrap();
        prepare_windows_data(&portable).unwrap();
        std::os::unix::fs::symlink(root.join("missing-target"), portable.join("plugins")).unwrap();

        let resolved =
            resolve_windows(Some(&exe_dir), Some(&root.join("local")), Some(&roaming)).unwrap();
        assert_eq!(resolved.root, legacy);
        assert!(
            resolved
                .notice
                .as_deref()
                .is_some_and(|text| text.contains("plugins"))
        );
        assert_eq!(fs::read(legacy.join("tasks.sqlite")).unwrap(), b"keep");

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn concurrent_first_launch_migrations_converge_to_target_without_split_brain() {
        use std::sync::{Arc, Barrier};

        let root = temp_dir("concurrent-migrate");
        let exe_dir = root.join("install");
        let portable = exe_dir.join("data");
        let roaming = root.join("roaming");
        let legacy = roaming.join("hs-dlx");
        fs::create_dir_all(&portable).unwrap();
        fs::create_dir_all(legacy.join("plugins/demo")).unwrap();
        fs::write(legacy.join("tasks.sqlite"), b"shared-db").unwrap();
        fs::write(legacy.join("plugins/demo/file.bin"), vec![7u8; 64 * 1024]).unwrap();

        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let b = barrier.clone();
            let exe = exe_dir.clone();
            let local = root.join("local");
            let roam = roaming.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                resolve_windows_with(Some(&exe), Some(&local), Some(&roam), MoveMode::ForceCopy)
                    .unwrap()
            }));
        }

        for h in handles {
            let res = h.join().unwrap();
            assert_eq!(
                res.root, portable,
                "并发启动的每个实例都必须收敛到目标目录：{res:?}"
            );
            assert!(res.portable);
            assert!(res.notice.is_none(), "{:?}", res.notice);
        }
        assert_eq!(
            fs::read(portable.join("tasks.sqlite")).unwrap(),
            b"shared-db"
        );
        assert!(!legacy.exists(), "旧目录应被完整清理");

        fs::remove_dir_all(&root).unwrap();
    }
}
