//! 插件子进程的操作系统级沙盒隔离。
//!
//! 对未声明 `browser-cookies` 权限的插件子进程施加最小权限隔离：
//! - **macOS**：启动时经 `responsibility_spawnattrs_setdisclaim` 脱离宿主应用的 TCC 责任链（不继承完全磁盘访问等系统授权），
//!   并套用 Seatbelt 配置（只读运行时与插件包目录，仅可读写插件私有数据/缓存目录及显式授权的下载任务目录，禁止在可写目录执行程序，
//!   仅允许 IP 出站连接与系统 DNS 解析，拒绝本地其他 Unix 域套接字与端口监听）。
//! - **Linux**：经 Landlock 施加文件系统白名单（同上读写与执行边界）、禁止监听本地端口及跨沙盒抽象套接字/信号。
//! - **Windows**：经受限主令牌（`CreateRestrictedToken` 双重 DACL 校验 + 低完整性级别 `Low Mandatory Level`）、按路径确定性隔离 SID
//!   最小权限 NTFS DACL（运行时与依赖 `site_dir` 只读加可执行映射，所属槽 `data`/`cache` 仅授予无执行位的读写修改目录继承权限，阻断访问兄弟账号槽、
//!   其他插件、宿主 `tasks.sqlite` 与用户主目录敏感文件）、`PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 句柄白名单与独立
//!   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object 原子进程树回收。当数据目录位于不支持持久文件权限的磁盘（如 FAT32 / exFAT /
//!   网络共享卷）时如实回报 [`UnsupportedReason::FilesystemLacksAcls`]，绝不伪装成已强隔离，同时仍由 Job Object 托管进程树。
//! - **其他环境**：如实回报 [`Support::Unsupported`] 与具体原因，由上层在界面与检查报告中明示「未隔离」。
//!
//! 当 [`support_for_path`]（或 [`support`]）返回 [`Support::Supported`] 时，沙盒挂载失败一律作为硬错误返回，绝不静默退回无隔离运行。

mod file_verify;
mod process;
mod python;
mod win_util;

pub use file_verify::{
    VerifiedFileProblem, canonicalize_existing_dir_no_reparse, ensure_verified_dir,
    open_verified_regular_file, verify_dir_tree_no_reparse, verify_no_reparse_under,
};
pub use process::{
    Child, ChildStderr, ChildStdin, ChildStdout, SpawnError, SpawnSpec, StdioMode, spawn,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// 当前系统可用的沙盒后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// macOS `responsibility_spawnattrs_setdisclaim` + Seatbelt（`sandbox-exec`）。
    MacosSeatbelt,
    /// Linux Landlock（附内核有效 ABI 版本号）。
    LinuxLandlock { abi: u32 },
    /// Windows 受限主令牌（Restricted Token + Low IL）+ 最小 NTFS DACL + Job Object。
    WindowsRestrictedToken,
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Backend::MacosSeatbelt => f.write_str("macOS Seatbelt"),
            Backend::LinuxLandlock { abi } => write!(f, "Linux Landlock ABI v{abi}"),
            Backend::WindowsRestrictedToken => f.write_str("Windows Restricted Token + Job Object"),
        }
    }
}

/// 当前系统或目标路径无法启用子进程沙盒隔离的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsupportedReason {
    /// macOS 系统库缺少所需的责任链脱离符号。
    MissingSymbol(&'static str),
    /// macOS 缺少系统沙盒辅助程序或基础配置。
    MissingHelper(&'static str),
    /// Linux 内核未编译或版本低于 5.13，不支持 Landlock（`ENOSYS`）。
    KernelUnsupported,
    /// Linux 内核启动参数未启用 Landlock 安全模块（`EOPNOTSUPP`）。
    KernelDisabled,
    /// Windows 当前运行环境无法创建受限主令牌或设置低完整性级别。
    WindowsTokenUnavailable,
    /// 插件数据目录所在磁盘不支持持久文件权限（需 NTFS / ReFS，当前如 exFAT / FAT32 / 共享卷）。
    FilesystemLacksAcls,
    /// 其他未适配的操作系统。
    OtherPlatform,
}

impl fmt::Display for UnsupportedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UnsupportedReason::MissingSymbol(sym) => {
                write!(f, "当前 macOS 缺少系统隔离接口（{sym}）")
            }
            UnsupportedReason::MissingHelper(path) => {
                write!(f, "当前 macOS 缺少系统沙盒组件（{path}）")
            }
            UnsupportedReason::KernelUnsupported => {
                f.write_str("当前 Linux 内核不支持 Landlock（需 Linux 5.13 及以上）")
            }
            UnsupportedReason::KernelDisabled => {
                f.write_str("当前 Linux 系统未启用 Landlock 安全模块")
            }
            UnsupportedReason::WindowsTokenUnavailable => {
                f.write_str("当前 Windows 环境无法创建受限隔离令牌")
            }
            UnsupportedReason::FilesystemLacksAcls => {
                f.write_str("数据目录所在磁盘不支持文件权限隔离（需 NTFS）")
            }
            UnsupportedReason::OtherPlatform => f.write_str("当前操作系统不支持插件进程隔离"),
        }
    }
}

/// 当前机器上的沙盒隔离支持状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    Supported(Backend),
    Unsupported(UnsupportedReason),
}

impl Support {
    /// 当前机器是否支持插件进程隔离。
    pub fn is_supported(self) -> bool {
        matches!(self, Support::Supported(_))
    }
}

/// 探测并缓存当前运行环境的沙盒隔离支持状态。
pub fn support() -> Support {
    static SUPPORT: OnceLock<Support> = OnceLock::new();
    *SUPPORT.get_or_init(detect_support)
}

fn detect_support() -> Support {
    #[cfg(target_os = "macos")]
    {
        macos::detect()
    }
    #[cfg(target_os = "linux")]
    {
        linux::detect()
    }
    #[cfg(windows)]
    {
        windows::detect()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        Support::Unsupported(UnsupportedReason::OtherPlatform)
    }
}

/// 探测当前机器在给定插件数据根目录 `data_path` 上的实际沙盒隔离支持状态。
///
/// 在 Windows 上会额外核对 `data_path` 所在卷是否支持持久文件权限（`FILE_PERSISTENT_ACLS`，如 NTFS / ReFS）；
/// 位于 FAT32 / exFAT 或网络共享卷时如实返回 [`UnsupportedReason::FilesystemLacksAcls`]。
pub fn support_for_path(data_path: &Path) -> Support {
    match support() {
        Support::Unsupported(reason) => Support::Unsupported(reason),
        Support::Supported(backend) => {
            #[cfg(windows)]
            {
                let _ = backend;
                windows::detect_for_path(data_path)
            }
            #[cfg(not(windows))]
            {
                let _ = data_path;
                Support::Supported(backend)
            }
        }
    }
}

/// 将宿主私有目录或文件 `path`（如便携 `data/` 根目录、`tasks.sqlite`、宿主私有 `verified/` 目录）收紧为仅当前用户可读写。
///
/// - **Unix**：目录设为 `0o700`，普通文件设为 `0o600`。
/// - **Windows**：在支持持久 ACL 的卷上设为受保护 DACL（仅 `SYSTEM`、`Administrators` 与当前进程用户完全控制），阻断来自 `D:\` 等盘符根目录的 `BUILTIN\Users` 继承。
pub fn restrict_path_to_current_user(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        let mode = if meta.is_dir() { 0o700 } else { 0o600 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        windows::restrict_path_to_current_user(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}

/// 构建或挂载子进程沙盒策略失败。
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Unsupported(UnsupportedReason),
    #[error("沙盒路径 {} 不合法：{reason}", path.display())]
    InvalidPath { path: PathBuf, reason: String },
    #[error("{action} {} 失败：{source}", path.display())]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("配置子进程沙盒失败：{0}")]
    Setup(String),
}

/// 单个插件子进程的文件系统访问白名单策略。
///
/// 默认放行出站 IP 网络、系统 DNS 解析与子进程派生；纯 QuickJS 等由宿主代发网络的插件可额外调用
/// [`Policy::forbid_network`] 与 [`Policy::forbid_fork`] 进一步收紧沙盒边界。未列入白名单的用户目录、
/// 应用数据库、其他插件数据目录、本地 Unix 域套接字、端口监听及可写目录内的程序执行一律拒绝。
#[derive(Debug, Clone)]
pub struct Policy {
    pub(crate) read_only_dirs: Vec<PathBuf>,
    pub(crate) read_only_files: Vec<PathBuf>,
    pub(crate) read_map_dirs: Vec<PathBuf>,
    pub(crate) read_exec_dirs: Vec<PathBuf>,
    pub(crate) read_exec_files: Vec<PathBuf>,
    pub(crate) read_write_dirs: Vec<PathBuf>,
    pub(crate) allow_network: bool,
    pub(crate) allow_fork: bool,
    #[cfg(target_os = "macos")]
    pub(crate) program_rewrites: std::collections::BTreeMap<PathBuf, PathBuf>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            read_only_dirs: Vec::new(),
            read_only_files: Vec::new(),
            read_map_dirs: Vec::new(),
            read_exec_dirs: Vec::new(),
            read_exec_files: Vec::new(),
            read_write_dirs: Vec::new(),
            allow_network: true,
            allow_fork: true,
            #[cfg(target_os = "macos")]
            program_rewrites: std::collections::BTreeMap::new(),
        }
    }
}

impl Policy {
    /// 创建空策略（仅含操作系统运行动态链接器、系统证书与 DNS 所需的最小系统基线）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 放行纯只读目录子树（不允许写入、映射动态库或执行程序，如插件源码目录与 SDK 目录）。
    pub fn allow_read_only_dir(&mut self, dir: impl Into<PathBuf>) -> &mut Self {
        self.read_only_dirs.push(dir.into());
        self
    }

    /// 放行单个纯只读文件（不放行其父目录，也不允许写入、映射动态库或执行程序，如后处理源输入媒体文件）。
    pub fn allow_read_only_file(&mut self, file: impl Into<PathBuf>) -> &mut Self {
        self.read_only_files.push(file.into());
        self
    }

    /// 放行只读且可映射原生动态扩展（`.so` / `.dylib`）的目录子树（如第三方依赖 `site-packages` 目录，不允许直接 `exec` 程序）。
    pub fn allow_read_map_dir(&mut self, dir: impl Into<PathBuf>) -> &mut Self {
        self.read_map_dirs.push(dir.into());
        self
    }

    /// 放行只读且可执行的目录子树（如独立打包的 Python 运行时安装目录）。
    pub fn allow_read_exec_dir(&mut self, dir: impl Into<PathBuf>) -> &mut Self {
        self.read_exec_dirs.push(dir.into());
        self
    }

    /// 放行单个可执行文件只读与执行（不放行其父目录，如 `qjs` 可执行文件）。
    pub fn allow_exec_file(&mut self, file: impl Into<PathBuf>) -> &mut Self {
        self.read_exec_files.push(file.into());
        self
    }

    /// 放行可读写目录子树（允许创建、写入、截断、删除与目录内重命名，禁止执行其中的文件）。
    pub fn allow_read_write_dir(&mut self, dir: impl Into<PathBuf>) -> &mut Self {
        self.read_write_dirs.push(dir.into());
        self
    }

    /// 禁止子进程直接建立出站网络连接与访问系统 DNS（用于全部网络经宿主 `host.http` 审计代理的纯 QuickJS 插件）。
    pub fn forbid_network(&mut self) -> &mut Self {
        self.allow_network = false;
        self
    }

    /// 禁止子进程再派生任何子进程（macOS 不放行 `process-fork`，Windows Job Object 限制活跃进程数为 1）。
    pub fn forbid_fork(&mut self) -> &mut Self {
        self.allow_fork = false;
        self
    }

    /// 解析并放行 Python 解释器 `python_bin` 所需的只读与可执行路径（兼容随应用分发的独立运行时、虚拟环境 `pyvenv.cfg` 与多层软链接）。
    pub fn allow_python_runtime(&mut self, python_bin: &Path) -> Result<&mut Self, Error> {
        python::collect_python_paths(python_bin, self)?;
        Ok(self)
    }

    /// 返回 `program` 在该沙盒策略下实际执行的目标程序路径（macOS 下 `/usr/bin/python3` 存根会被重写为激活开发者目录内的真实解释器）。
    pub fn effective_program(&self, program: &Path) -> PathBuf {
        #[cfg(target_os = "macos")]
        if let Some(target) = macos::lookup_program_rewrite(program, &self.program_rewrites) {
            return target.to_path_buf();
        }
        program.to_path_buf()
    }
}

/// 将沙盒策略 `policy` 挂载到已完成程序、参数与环境变量配置的 `command` 上。
///
/// 调用约定：必须在 `command` 的可执行程序、全部命令行参数与环境变量修改完成后调用（macOS 下在此处固化传给
/// `sandbox-exec` 的参数与环境向量）。当前平台不支持隔离时返回 [`Error::Unsupported`]。
pub fn apply(command: &mut tokio::process::Command, policy: &Policy) -> Result<(), Error> {
    match support() {
        Support::Unsupported(reason) => return Err(Error::Unsupported(reason)),
        Support::Supported(_) => {}
    }
    apply_platform(command, policy)
}

#[cfg(target_os = "macos")]
fn apply_platform(command: &mut tokio::process::Command, policy: &Policy) -> Result<(), Error> {
    macos::apply(command, policy)
}

#[cfg(target_os = "linux")]
fn apply_platform(command: &mut tokio::process::Command, policy: &Policy) -> Result<(), Error> {
    linux::apply(command, policy)
}

#[cfg(windows)]
fn apply_platform(_command: &mut tokio::process::Command, _policy: &Policy) -> Result<(), Error> {
    Err(Error::Setup(
        "Windows 沙盒不支持 pre_exec，请通过 solen_sandbox::spawn 启动受管进程".to_owned(),
    ))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn apply_platform(_command: &mut tokio::process::Command, _policy: &Policy) -> Result<(), Error> {
    let Support::Unsupported(reason) = support() else {
        unreachable!("未适配平台不会返回 Supported");
    };
    Err(Error::Unsupported(reason))
}

/// 查询进程 `pid` 在 macOS TCC 下的责任进程 PID（仅 macOS 可用，供集成测试核对 disclaim 生效）。
#[cfg(target_os = "macos")]
pub fn responsible_pid(pid: u32) -> Option<u32> {
    macos::responsible_pid(pid)
}
