//! 插件子进程的操作系统级沙盒隔离。
//!
//! 对未声明 `browser-cookies` 权限的插件子进程施加最小权限隔离：
//! - **macOS**：启动时经 `responsibility_spawnattrs_setdisclaim` 脱离宿主应用的 TCC 责任链（不继承完全磁盘访问等系统授权），
//!   并套用 Seatbelt 配置（只读运行时与插件包目录，仅可读写插件私有数据/缓存目录及显式授权的下载任务目录，禁止在可写目录执行程序，
//!   仅允许 IP 出站连接与系统 DNS 解析，拒绝本地其他 Unix 域套接字与端口监听）。
//! - **Linux**：经 Landlock 施加文件系统白名单（同上读写与执行边界）、禁止监听本地端口及跨沙盒抽象套接字/信号。
//! - **Windows 及其他环境**：如实回报 [`Support::Unsupported`] 与具体原因，由上层在界面与检查报告中明示「未隔离」。
//!
//! 当 [`support()`] 返回 [`Support::Supported`] 时，[`apply`] 挂载失败一律作为硬错误返回，绝不静默退回无隔离运行。

mod file_verify;
mod python;

pub use file_verify::{VerifiedFileProblem, open_verified_regular_file};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// 当前系统可用的沙盒后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// macOS `responsibility_spawnattrs_setdisclaim` + Seatbelt（`sandbox-exec`）。
    MacosSeatbelt,
    /// Linux Landlock（附内核有效 ABI 版本号）。
    LinuxLandlock { abi: u32 },
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Backend::MacosSeatbelt => f.write_str("macOS Seatbelt"),
            Backend::LinuxLandlock { abi } => write!(f, "Linux Landlock ABI v{abi}"),
        }
    }
}

/// 当前系统无法启用子进程沙盒隔离的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsupportedReason {
    /// Windows 当前版本尚未实现受限令牌 / AppContainer 隔离。
    Windows,
    /// macOS 系统库缺少所需的责任链脱离符号。
    MissingSymbol(&'static str),
    /// macOS 缺少系统沙盒辅助程序或基础配置。
    MissingHelper(&'static str),
    /// Linux 内核未编译或版本低于 5.13，不支持 Landlock（`ENOSYS`）。
    KernelUnsupported,
    /// Linux 内核启动参数未启用 Landlock 安全模块（`EOPNOTSUPP`）。
    KernelDisabled,
    /// 其他未适配的操作系统。
    OtherPlatform,
}

impl fmt::Display for UnsupportedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UnsupportedReason::Windows => f.write_str("Windows 当前版本暂不支持插件进程隔离"),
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
        Support::Unsupported(UnsupportedReason::Windows)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        Support::Unsupported(UnsupportedReason::OtherPlatform)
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
/// 出站 IP 网络与系统 DNS 解析固定放行；未列入白名单的用户目录、应用数据库、其他插件数据目录、
/// 本地 Unix 域套接字、端口监听及可写目录内的程序执行一律拒绝。
#[derive(Debug, Clone, Default)]
pub struct Policy {
    pub(crate) read_only_dirs: Vec<PathBuf>,
    pub(crate) read_map_dirs: Vec<PathBuf>,
    pub(crate) read_exec_dirs: Vec<PathBuf>,
    pub(crate) read_exec_files: Vec<PathBuf>,
    pub(crate) read_write_dirs: Vec<PathBuf>,
    #[cfg(target_os = "macos")]
    pub(crate) program_rewrites: std::collections::BTreeMap<PathBuf, PathBuf>,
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

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn apply_platform(_command: &mut tokio::process::Command, _policy: &Policy) -> Result<(), Error> {
    let Support::Unsupported(reason) = support() else {
        unreachable!("非 macOS / Linux 平台不会返回 Supported");
    };
    Err(Error::Unsupported(reason))
}

/// 查询进程 `pid` 在 macOS TCC 下的责任进程 PID（仅 macOS 可用，供集成测试核对 disclaim 生效）。
#[cfg(target_os = "macos")]
pub fn responsible_pid(pid: u32) -> Option<u32> {
    macos::responsible_pid(pid)
}
