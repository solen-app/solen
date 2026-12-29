//! macOS 插件子进程隔离：`responsibility_spawnattrs_setdisclaim` 脱离宿主 TCC 责任链 + Seatbelt（`sandbox-exec`）。
//!
//! 为避免多线程进程在 `fork()` 后调用非异步信号安全的堆分配函数（`sandbox_init`、`posix_spawnattr_init` 内部均调用
//! `malloc`），本模块在父进程中完成 SBPL 配置生成、`posix_spawnattr_t` 与 `posix_spawn_file_actions_t` 初始化及参数向量分配；
//! `pre_exec` 闭包内仅执行单条无堆分配的 `libc::posix_spawn`（`POSIX_SPAWN_SETEXEC | POSIX_SPAWN_CLOEXEC_DEFAULT`），
//! 在内核态原子脱离父进程责任链、关闭 `>2` 的文件描述符并原地替换为 `/usr/bin/sandbox-exec`。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fmt::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};

use crate::{Backend, Error, Policy, Support, UnsupportedReason};

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
const SANDBOX_EXEC_CSTR: &CStr = c"/usr/bin/sandbox-exec";
const SYSTEM_SB: &str = "/System/Library/Sandbox/Profiles/system.sb";
const SYSTEM_SB_CSTR: &CStr = c"/System/Library/Sandbox/Profiles/system.sb";
const DISCLAIM_NAME: &str = "responsibility_spawnattrs_setdisclaim";
const DISCLAIM_SYM: &CStr = c"responsibility_spawnattrs_setdisclaim";
const RESP_PID_SYM: &CStr = c"responsibility_get_pid_responsible_for_pid";
/// 软链接逐跳展开的最大跳数上限（防止环状或自增型相对软链接导致无限展开）。
const MAX_SYMLINKS: usize = 64;

/// `<sys/spawn.h>` 中的 Darwin 专用标志：原地 `exec` 当前进程映像，不派生新 PID。
const POSIX_SPAWN_SETEXEC: libc::c_short = 0x0040;
/// `<sys/spawn.h>` 中的 Darwin 专用标志：除 `file_actions` 显式保留的描述符外一律 close-on-exec。
const POSIX_SPAWN_CLOEXEC_DEFAULT: libc::c_short = 0x4000;

type SetDisclaimFn = unsafe extern "C" fn(*mut libc::posix_spawnattr_t, libc::c_int) -> libc::c_int;
type GetResponsiblePidFn = unsafe extern "C" fn(libc::pid_t) -> libc::pid_t;

unsafe extern "C" {
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        filedes: libc::c_int,
    ) -> libc::c_int;
}

fn lookup_set_disclaim() -> Option<SetDisclaimFn> {
    // SAFETY: `RTLD_DEFAULT` 在已加载的动态库命名空间中查找以 NUL 结尾的常量符号名，无指针越界或并发修改。
    let raw = unsafe { libc::dlsym(libc::RTLD_DEFAULT, DISCLAIM_SYM.as_ptr()) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `libSystem` 导出的 `responsibility_spawnattrs_setdisclaim` 原型为
    // `int (*)(posix_spawnattr_t *, int)`，与 `SetDisclaimFn` 完全一致；已确认 `raw` 非空。
    let func = unsafe { std::mem::transmute::<*mut libc::c_void, SetDisclaimFn>(raw) };
    Some(func)
}

pub(crate) fn detect() -> Support {
    if lookup_set_disclaim().is_none() {
        return Support::Unsupported(UnsupportedReason::MissingSymbol(DISCLAIM_NAME));
    }
    // SAFETY: `SANDBOX_EXEC_CSTR` 为静态 NUL 结尾路径常量，`access` 只读检查文件可执行权限。
    let exec_ok = unsafe { libc::access(SANDBOX_EXEC_CSTR.as_ptr(), libc::X_OK) } == 0;
    if !exec_ok {
        return Support::Unsupported(UnsupportedReason::MissingHelper(SANDBOX_EXEC));
    }
    // SAFETY: `SYSTEM_SB_CSTR` 为静态 NUL 结尾路径常量，`access` 只读检查基础沙盒配置可读。
    let sb_ok = unsafe { libc::access(SYSTEM_SB_CSTR.as_ptr(), libc::R_OK) } == 0;
    if !sb_ok {
        return Support::Unsupported(UnsupportedReason::MissingHelper(SYSTEM_SB));
    }
    Support::Supported(Backend::MacosSeatbelt)
}

pub(crate) fn responsible_pid(pid: u32) -> Option<u32> {
    let pid_i32 = libc::pid_t::try_from(pid).ok()?;
    // SAFETY: `RESP_PID_SYM` 为静态 NUL 结尾符号名，在当前进程已加载符号表中只读查询。
    let raw = unsafe { libc::dlsym(libc::RTLD_DEFAULT, RESP_PID_SYM.as_ptr()) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `libSystem` 中 `responsibility_get_pid_responsible_for_pid` 签名为 `pid_t (*)(pid_t)`，且已确认非空。
    let func = unsafe { std::mem::transmute::<*mut libc::c_void, GetResponsiblePidFn>(raw) };
    // SAFETY: 传入合法正整数 `pid_t`，失败时内核包装返回 `-1`。
    let resp = unsafe { func(pid_i32) };
    u32::try_from(resp).ok()
}

pub(crate) fn apply(command: &mut tokio::process::Command, policy: &Policy) -> Result<(), Error> {
    let set_disclaim = lookup_set_disclaim().ok_or(Error::Unsupported(
        UnsupportedReason::MissingSymbol(DISCLAIM_NAME),
    ))?;
    let profile = build_profile(policy)?;
    let plan = SpawnPlan::from_command(
        command.as_std_mut(),
        &profile,
        &policy.program_rewrites,
        set_disclaim,
    )?;

    // SAFETY: `plan` 的所有堆分配与系统属性均已在父进程中构造完毕；闭包在 `fork()` 后的子进程中仅调用单条异步信号安全的
    // `libc::posix_spawn`（`POSIX_SPAWN_SETEXEC`），不分配内存、不触碰全局锁，成功时原地替换进程映像，失败时仅用栈值返回 `errno`。
    unsafe {
        command.pre_exec(move || plan.exec_in_place());
    }
    Ok(())
}

pub(crate) fn lookup_program_rewrite<'a>(
    program: &Path,
    rewrites: &'a BTreeMap<PathBuf, PathBuf>,
) -> Option<&'a Path> {
    if rewrites.is_empty() {
        return None;
    }
    if let Some(target) = rewrites.get(program) {
        return Some(target.as_path());
    }
    if let Ok(abs) = std::path::absolute(program)
        && let Some(target) = rewrites.get(&abs)
    {
        return Some(target.as_path());
    }
    if let Ok(real) = std::fs::canonicalize(program)
        && let Some(target) = rewrites.get(&real)
    {
        return Some(target.as_path());
    }
    None
}

/// 生成最小权限的 Seatbelt SBPL 策略文本。
fn build_profile(policy: &Policy) -> Result<String, Error> {
    let mut metadata_literals: BTreeSet<String> = BTreeSet::new();
    let mut read_subpaths: BTreeSet<String> = BTreeSet::new();
    let mut read_literals: BTreeSet<String> = BTreeSet::new();
    let mut map_subpaths: BTreeSet<String> = BTreeSet::new();
    let mut map_literals: BTreeSet<String> = BTreeSet::new();
    let mut exec_subpaths: BTreeSet<String> = BTreeSet::new();
    let mut exec_literals: BTreeSet<String> = BTreeSet::new();
    let mut write_subpaths: BTreeSet<String> = BTreeSet::new();

    for path in ["/private", "/etc", "/tmp", "/var"] {
        metadata_literals.insert(escape_sbpl_path(Path::new(path))?);
    }

    for dir in &policy.read_only_dirs {
        let resolved = resolve_and_record_ancestors(dir, &mut metadata_literals)?;
        read_subpaths.insert(escape_sbpl_path(&resolved)?);
    }
    for file in &policy.read_only_files {
        let resolved = resolve_and_record_ancestors(file, &mut metadata_literals)?;
        read_literals.insert(escape_sbpl_path(&resolved)?);
    }
    for dir in &policy.read_map_dirs {
        let resolved = resolve_and_record_ancestors(dir, &mut metadata_literals)?;
        let escaped = escape_sbpl_path(&resolved)?;
        read_subpaths.insert(escaped.clone());
        map_subpaths.insert(escaped);
    }
    for dir in &policy.read_exec_dirs {
        let resolved = resolve_and_record_ancestors(dir, &mut metadata_literals)?;
        let escaped = escape_sbpl_path(&resolved)?;
        read_subpaths.insert(escaped.clone());
        map_subpaths.insert(escaped.clone());
        exec_subpaths.insert(escaped);
    }
    for file in &policy.read_exec_files {
        let resolved = resolve_and_record_ancestors(file, &mut metadata_literals)?;
        let escaped = escape_sbpl_path(&resolved)?;
        read_literals.insert(escaped.clone());
        map_literals.insert(escaped.clone());
        exec_literals.insert(escaped);
    }
    for dir in &policy.read_write_dirs {
        let resolved = resolve_and_record_ancestors(dir, &mut metadata_literals)?;
        let escaped = escape_sbpl_path(&resolved)?;
        read_subpaths.insert(escaped.clone());
        write_subpaths.insert(escaped);
    }

    let mut out = String::with_capacity(2048);
    out.push_str("(version 1)\n(deny default)\n(import \"system.sb\")\n");
    if policy.allow_fork {
        out.push_str("(allow process-fork)\n");
    }
    out.push_str("(allow signal (target self))\n");
    if policy.allow_fork {
        out.push_str("(allow signal (target children))\n");
    }
    out.push_str("(allow process-info* (target self))\n");

    write_allow_block(&mut out, "file-read-metadata", &[], &metadata_literals);

    let mut all_read_literals = if policy.allow_network {
        BTreeSet::from([
            "/private/etc/hosts".to_owned(),
            "/private/etc/resolv.conf".to_owned(),
            "/private/var/run/resolv.conf".to_owned(),
        ])
    } else {
        BTreeSet::new()
    };
    all_read_literals.extend(read_literals);
    let mut all_read_subpaths = if policy.allow_network {
        BTreeSet::from(["/private/etc/ssl".to_owned()])
    } else {
        BTreeSet::new()
    };
    all_read_subpaths.extend(read_subpaths);
    write_allow_block(
        &mut out,
        "file-read*",
        &all_read_subpaths,
        &all_read_literals,
    );

    write_allow_block(
        &mut out,
        "file-map-executable",
        &map_subpaths,
        &map_literals,
    );
    write_allow_block(&mut out, "process-exec", &exec_subpaths, &exec_literals);
    write_allow_block(&mut out, "file-write*", &write_subpaths, &BTreeSet::new());

    if policy.allow_network {
        out.push_str(
            "(allow network-outbound\n  (remote ip)\n  (literal \"/private/var/run/mDNSResponder\"))\n",
        );
    }

    Ok(out)
}

/// 仅当存在至少一条路径过滤条件时才生成 `(allow <op> ...)`，严防空列表退化为无过滤器的全局放行。
fn write_allow_block<'a>(
    out: &mut String,
    op: &str,
    subpaths: impl IntoIterator<Item = &'a String>,
    literals: impl IntoIterator<Item = &'a String>,
) {
    let subs: Vec<&String> = subpaths.into_iter().collect();
    let lits: Vec<&String> = literals.into_iter().collect();
    if subs.is_empty() && lits.is_empty() {
        return;
    }
    let _ = writeln!(out, "(allow {op}");
    for sub in subs {
        let _ = writeln!(out, "  (subpath \"{sub}\")");
    }
    for lit in lits {
        let _ = writeln!(out, "  (literal \"{lit}\")");
    }
    out.push_str(")\n");
}

/// 按内核路径解析顺序逐跳解开全部目录与文件符号链接，记录沿途每一跳的真实物理祖先与符号链接节点自身，
/// 供 `file-read-metadata` 允许 `lstat`/`readlink` 遍历；超出 [`MAX_SYMLINKS`] 时返回 `ELOOP` 错误。
fn resolve_and_record_ancestors(
    path: &Path,
    metadata_literals: &mut BTreeSet<String>,
) -> Result<PathBuf, Error> {
    let abs = std::path::absolute(path).map_err(|source| Error::Io {
        action: "规整沙盒路径",
        path: path.to_path_buf(),
        source,
    })?;

    let mut remaining: VecDeque<OsString> = VecDeque::new();
    for comp in abs.components() {
        match comp {
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            Component::ParentDir => remaining.push_back(OsString::from("..")),
            Component::Normal(part) => remaining.push_back(part.to_os_string()),
        }
    }

    let mut resolved = PathBuf::from("/");
    metadata_literals.insert("/".to_owned());
    let mut symlinks = 0usize;

    while let Some(part) = remaining.pop_front() {
        if part == "." || part.is_empty() {
            continue;
        }
        if part == ".." {
            resolved.pop();
            if resolved.as_os_str().is_empty() {
                resolved.push("/");
            }
            metadata_literals.insert(escape_sbpl_path(&resolved)?);
            continue;
        }

        metadata_literals.insert(escape_sbpl_path(&resolved)?);
        let next = resolved.join(&part);

        match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                metadata_literals.insert(escape_sbpl_path(&next)?);
                symlinks += 1;
                if symlinks > MAX_SYMLINKS {
                    return Err(Error::Io {
                        action: "展开沙盒路径符号链接",
                        path: path.to_path_buf(),
                        source: std::io::Error::from_raw_os_error(libc::ELOOP),
                    });
                }
                let target = std::fs::read_link(&next).map_err(|source| Error::Io {
                    action: "读取符号链接",
                    path: next,
                    source,
                })?;
                if target.is_absolute() {
                    resolved = PathBuf::from("/");
                }
                let target_parts: Vec<OsString> = target
                    .components()
                    .filter_map(|c| match c {
                        Component::RootDir | Component::CurDir | Component::Prefix(_) => None,
                        Component::ParentDir => Some(OsString::from("..")),
                        Component::Normal(s) => Some(s.to_os_string()),
                    })
                    .collect();
                for item in target_parts.into_iter().rev() {
                    remaining.push_front(item);
                }
            }
            Ok(_) | Err(_) => {
                resolved = next;
            }
        }
    }

    let canonical = canonicalize_existing_prefix(&resolved)?;
    for ancestor in canonical.ancestors().skip(1) {
        if !ancestor.as_os_str().is_empty() {
            metadata_literals.insert(escape_sbpl_path(ancestor)?);
        }
    }
    Ok(canonical)
}

/// 若完整路径已存在则直接 `canonicalize`；若末尾子目录尚不存在，则对最长已存在祖先执行 `canonicalize` 后拼接剩余组件。
fn canonicalize_existing_prefix(abs: &Path) -> Result<PathBuf, Error> {
    if let Ok(real) = std::fs::canonicalize(abs) {
        return Ok(real);
    }
    let mut tail: Vec<&OsStr> = Vec::new();
    let mut cur = abs;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name);
        }
        if let Ok(real_parent) = std::fs::canonicalize(parent) {
            let mut rebuilt = real_parent;
            for part in tail.into_iter().rev() {
                rebuilt.push(part);
            }
            return Ok(rebuilt);
        }
        cur = parent;
    }
    Ok(abs.to_path_buf())
}

fn escape_sbpl_path(path: &Path) -> Result<String, Error> {
    let Some(utf8) = path.to_str() else {
        return Err(Error::InvalidPath {
            path: path.to_path_buf(),
            reason: "路径不是有效的 UTF-8".to_owned(),
        });
    };
    if utf8.is_empty() || utf8.chars().any(char::is_control) {
        return Err(Error::InvalidPath {
            path: path.to_path_buf(),
            reason: "路径为空或包含控制字符".to_owned(),
        });
    }
    let mut escaped = String::with_capacity(utf8.len());
    for ch in utf8.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            other => escaped.push(other),
        }
    }
    Ok(escaped)
}

struct SpawnAttr {
    raw: libc::posix_spawnattr_t,
}

impl SpawnAttr {
    fn new_disclaimed(set_disclaim: SetDisclaimFn) -> Result<Self, Error> {
        let mut raw: libc::posix_spawnattr_t = std::ptr::null_mut();
        // SAFETY: 传入栈上有效可写指针以初始化 `posix_spawnattr_t`。
        let init_rc = unsafe { libc::posix_spawnattr_init(&mut raw) };
        if init_rc != 0 {
            return Err(Error::Setup(format!(
                "posix_spawnattr_init 失败：{}",
                std::io::Error::from_raw_os_error(init_rc)
            )));
        }
        let mut attr = SpawnAttr { raw };

        let flags = POSIX_SPAWN_SETEXEC | POSIX_SPAWN_CLOEXEC_DEFAULT;
        // SAFETY: `attr.raw` 为已初始化的 `posix_spawnattr_t`，传入其可变引用设置标志位。
        let flag_rc = unsafe { libc::posix_spawnattr_setflags(&mut attr.raw, flags) };
        if flag_rc != 0 {
            return Err(Error::Setup(format!(
                "posix_spawnattr_setflags 失败：{}",
                std::io::Error::from_raw_os_error(flag_rc)
            )));
        }

        // SAFETY: `set_disclaim` 来自 `libSystem`，传入已初始化的 `attr.raw` 启用责任链脱离。
        let disclaim_rc = unsafe { set_disclaim(&mut attr.raw, 1) };
        if disclaim_rc != 0 {
            return Err(Error::Setup(format!(
                "{DISCLAIM_NAME} 失败：{}",
                std::io::Error::from_raw_os_error(disclaim_rc)
            )));
        }
        Ok(attr)
    }
}

impl Drop for SpawnAttr {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` 由 `posix_spawnattr_init` 成功创建且仅在 `Drop` 中销毁一次。
            let _rc = unsafe { libc::posix_spawnattr_destroy(&mut self.raw) };
        }
    }
}

struct FileActions {
    raw: libc::posix_spawn_file_actions_t,
}

impl FileActions {
    fn inherit_stdio() -> Result<Self, Error> {
        let mut raw: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
        // SAFETY: 传入栈上有效可写指针初始化 `posix_spawn_file_actions_t`。
        let init_rc = unsafe { libc::posix_spawn_file_actions_init(&mut raw) };
        if init_rc != 0 {
            return Err(Error::Setup(format!(
                "posix_spawn_file_actions_init 失败：{}",
                std::io::Error::from_raw_os_error(init_rc)
            )));
        }
        let mut actions = FileActions { raw };
        for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            // SAFETY: `actions.raw` 已初始化，显式保留标准输入/输出/错误描述符 `0, 1, 2` 跨 `POSIX_SPAWN_CLOEXEC_DEFAULT` 继承。
            let rc = unsafe { posix_spawn_file_actions_addinherit_np(&mut actions.raw, fd) };
            if rc != 0 {
                return Err(Error::Setup(format!(
                    "posix_spawn_file_actions_addinherit_np({fd}) 失败：{}",
                    std::io::Error::from_raw_os_error(rc)
                )));
            }
        }
        Ok(actions)
    }
}

impl Drop for FileActions {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` 由 `posix_spawn_file_actions_init` 成功创建且仅在 `Drop` 中销毁一次。
            let _rc = unsafe { libc::posix_spawn_file_actions_destroy(&mut self.raw) };
        }
    }
}

struct SpawnPlan {
    helper: CString,
    _args_owned: Vec<CString>,
    argv_ptrs: Vec<*mut libc::c_char>,
    _envs_owned: Vec<CString>,
    envp_ptrs: Vec<*mut libc::c_char>,
    attr: SpawnAttr,
    actions: FileActions,
}

// SAFETY: `SpawnPlan` 在构造完成后不可变；`argv_ptrs` 与 `envp_ptrs` 仅指向同结构体内 `_args_owned`、`_envs_owned`
// 持有的堆上只读 C 字符串缓冲区（`CString` 移动不改变其堆地址）；`attr` 与 `actions` 构造后只向内核传递不可变引用，并在 `Drop` 时销毁。
unsafe impl Send for SpawnPlan {}
// SAFETY: 同 `Send`，所有字段在构造后只读访问，无内部可变性。
unsafe impl Sync for SpawnPlan {}

impl SpawnPlan {
    fn from_command(
        cmd: &mut std::process::Command,
        profile: &str,
        rewrites: &BTreeMap<PathBuf, PathBuf>,
        set_disclaim: SetDisclaimFn,
    ) -> Result<Self, Error> {
        let helper = CString::new(SANDBOX_EXEC).expect("常量不含 NUL");
        let profile_c = CString::new(profile)
            .map_err(|_| Error::Setup("生成的 Seatbelt 配置包含 NUL 字节".to_owned()))?;

        let raw_prog = Path::new(cmd.get_program());
        let effective_prog = lookup_program_rewrite(raw_prog, rewrites)
            .map_or_else(|| cmd.get_program(), Path::as_os_str);

        let mut args_owned = Vec::with_capacity(5 + cmd.get_args().len());
        args_owned.push(helper.clone());
        args_owned.push(CString::new("-p").expect("常量不含 NUL"));
        args_owned.push(profile_c);
        args_owned.push(CString::new("--").expect("常量不含 NUL"));
        args_owned.push(os_to_cstring(effective_prog, "程序路径")?);
        for arg in cmd.get_args() {
            args_owned.push(os_to_cstring(arg, "命令行参数")?);
        }
        let mut argv_ptrs: Vec<*mut libc::c_char> = args_owned
            .iter()
            .map(|item| item.as_ptr().cast_mut())
            .collect();
        argv_ptrs.push(std::ptr::null_mut());

        let cleared = command_cleared_env(cmd);
        let mut env_map: BTreeMap<OsString, OsString> = if cleared {
            BTreeMap::new()
        } else {
            std::env::vars_os().collect()
        };
        for (key, val) in cmd.get_envs() {
            match val {
                Some(v) => {
                    env_map.insert(key.to_os_string(), v.to_os_string());
                }
                None => {
                    env_map.remove(key);
                }
            }
        }
        let mut envs_owned = Vec::with_capacity(env_map.len());
        for (key, val) in env_map {
            if key.as_bytes().contains(&0) || val.as_bytes().contains(&0) {
                continue;
            }
            let mut pair = Vec::with_capacity(key.len() + 1 + val.len());
            pair.extend_from_slice(key.as_bytes());
            pair.push(b'=');
            pair.extend_from_slice(val.as_bytes());
            envs_owned.push(CString::new(pair).expect("上方已过滤 NUL 字节"));
        }
        let mut envp_ptrs: Vec<*mut libc::c_char> = envs_owned
            .iter()
            .map(|item| item.as_ptr().cast_mut())
            .collect();
        envp_ptrs.push(std::ptr::null_mut());

        let attr = SpawnAttr::new_disclaimed(set_disclaim)?;
        let actions = FileActions::inherit_stdio()?;

        Ok(SpawnPlan {
            helper,
            _args_owned: args_owned,
            argv_ptrs,
            _envs_owned: envs_owned,
            envp_ptrs,
            attr,
            actions,
        })
    }

    fn exec_in_place(&self) -> std::io::Result<()> {
        // SAFETY: `helper` 为 NUL 结尾有效路径，`actions.raw` 与 `attr.raw` 在父进程中已初始化完毕且只读，
        // `argv_ptrs` 与 `envp_ptrs` 均以空指针结尾且元素在 `self` 存活期有效；`POSIX_SPAWN_SETEXEC` 原地替换当前子进程映像。
        let rc = unsafe {
            libc::posix_spawn(
                std::ptr::null_mut(),
                self.helper.as_ptr(),
                &self.actions.raw,
                &self.attr.raw,
                self.argv_ptrs.as_ptr(),
                self.envp_ptrs.as_ptr(),
            )
        };
        let errno = if rc == 0 { libc::EIO } else { rc };
        Err(std::io::Error::from_raw_os_error(errno))
    }
}

fn os_to_cstring(value: &OsStr, label: &str) -> Result<CString, Error> {
    CString::new(value.as_bytes())
        .map_err(|_| Error::Setup(format!("{label}包含不允许的 NUL 字节")))
}

/// 检测 `cmd` 是否调用过 `Command::env_clear()`。
///
/// 标准库 `CommandEnv` 在 `clear == true` 时调用 `env_remove` 不会在 `get_envs()` 中留下 `(key, None)` 记录，
/// 而在 `clear == false` 时会记录 `(key, None)` 以屏蔽继承的同名父进程环境变量。
fn command_cleared_env(cmd: &mut std::process::Command) -> bool {
    let mut probe = String::from("__SOLEN_SANDBOX_ENV_PROBE__");
    while cmd.get_envs().any(|(k, _)| k == OsStr::new(&probe)) {
        probe.push('_');
    }
    cmd.env_remove(&probe);
    let recorded_removal = cmd
        .get_envs()
        .any(|(k, v)| k == OsStr::new(&probe) && v.is_none());
    !recorded_removal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_policy_never_emits_unfiltered_write_or_exec_rules() {
        let profile = build_profile(&Policy::new()).unwrap();
        assert!(profile.contains("(deny default)"));
        assert!(!profile.contains("(allow file-write*"));
        assert!(!profile.contains("(allow process-exec"));
        assert!(!profile.contains("(allow file-map-executable"));
        assert!(profile.contains("(remote ip)"));
    }

    #[test]
    fn sbpl_path_escaping_quotes_backslashes_and_rejects_control_chars() {
        let tricky = Path::new("/tmp/a\"b\\c");
        assert_eq!(escape_sbpl_path(tricky).unwrap(), "/tmp/a\\\"b\\\\c");
        let bad = Path::new("/tmp/line\nbreak");
        assert!(escape_sbpl_path(bad).is_err());
    }

    #[test]
    fn nested_symlinks_under_tmp_record_physical_ancestors_and_reject_self_growing_loops() {
        // `/tmp` 在 macOS 上本身是 `/tmp -> private/tmp` 符号链接，验证外层目录软链接与内层相对软链接逐跳解析
        let root = PathBuf::from(format!("/tmp/solen-sbx-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("real_base/target_dir")).unwrap();
        let target_file = root.join("real_base/target_dir/tool");
        std::fs::write(&target_file, b"ok").unwrap();

        std::fs::create_dir_all(root.join("outer")).unwrap();
        std::os::unix::fs::symlink("../real_base", root.join("outer/dir_link")).unwrap();
        std::os::unix::fs::symlink("target_dir/tool", root.join("real_base/file_link")).unwrap();

        let chained = root.join("outer/dir_link/file_link");
        let mut meta = BTreeSet::new();
        let resolved = resolve_and_record_ancestors(&chained, &mut meta).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&target_file).unwrap());

        let physical_root = std::fs::canonicalize(&root).unwrap();
        let physical_dir_link = physical_root.join("outer/dir_link");
        let physical_file_link = physical_root.join("real_base/file_link");
        assert!(
            meta.contains(physical_dir_link.to_str().unwrap()),
            "必须记录解开 /tmp 后的内层目录软链接真实路径：{meta:?}"
        );
        assert!(
            meta.contains(physical_file_link.to_str().unwrap()),
            "必须记录解开 dir_link 后的内层文件软链接真实路径：{meta:?}"
        );

        // 自增型相对软链接（`grow -> grow/grow`）在超出 MAX_SYMLINKS 后立即报 ELOOP 终止
        std::os::unix::fs::symlink("grow/grow", root.join("grow")).unwrap();
        let err = resolve_and_record_ancestors(&root.join("grow/leaf"), &mut meta).unwrap_err();
        match err {
            Error::Io { source, .. } => assert_eq!(source.raw_os_error(), Some(libc::ELOOP)),
            other => panic!("预期返回 ELOOP：{other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_only_file_grants_literal_read_without_write() {
        let mut policy = Policy::new();
        policy.allow_read_only_file("/etc/hosts");
        let profile = build_profile(&policy).unwrap();
        assert!(profile.contains("(literal \"/private/etc/hosts\")"));
        assert!(!profile.contains("(allow file-write*"));
    }

    #[test]
    fn tightened_quickjs_policy_forbids_network_and_fork() {
        let mut policy = Policy::new();
        policy.forbid_network().forbid_fork();
        let profile = build_profile(&policy).unwrap();
        assert!(!profile.contains("(allow process-fork)"));
        assert!(!profile.contains("(allow network-outbound"));
        assert!(!profile.contains("(remote ip)"));
    }

    #[test]
    fn command_cleared_env_detects_env_clear_accurately() {
        let mut inherited = std::process::Command::new("/bin/echo");
        inherited.env("ONLY_ADD", "1");
        assert!(!command_cleared_env(&mut inherited));

        let mut cleared = std::process::Command::new("/bin/echo");
        cleared.env_clear();
        cleared.env("ONLY_ADD", "1");
        assert!(command_cleared_env(&mut cleared));
    }
}
