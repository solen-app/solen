//! 跨平台插件子进程启动与进程组 / Job Object 生命周期托管。

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{ExitStatus, Output};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, ReadBuf};

use crate::{Error, Policy};

/// 子进程标准流重定向方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdioMode {
    /// 建立父子异步匿名管道。
    Piped,
    /// 重定向至空设备（`/dev/null` 或 `NUL`）。
    Null,
}

/// 启动插件子进程的跨平台命令描述。
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<OsString>,
    pub(crate) current_dir: Option<PathBuf>,
    pub(crate) env_clear: bool,
    pub(crate) envs: BTreeMap<OsString, OsString>,
    pub(crate) env_remove: BTreeSet<OsString>,
    pub(crate) stdin: StdioMode,
    pub(crate) stdout: StdioMode,
    pub(crate) stderr: StdioMode,
    pub(crate) kill_on_drop: bool,
}

impl SpawnSpec {
    /// 以目标可执行程序路径构造默认命令（标准流默认 `Null`，继承环境变量，`kill_on_drop = false`）。
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            current_dir: None,
            env_clear: false,
            envs: BTreeMap::new(),
            env_remove: BTreeSet::new(),
            stdin: StdioMode::Null,
            stdout: StdioMode::Null,
            stderr: StdioMode::Null,
            kill_on_drop: false,
        }
    }

    /// 返回目标可执行程序路径。
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// 追加单个命令行参数。
    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    /// 追加一组命令行参数。
    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for a in args {
            self.args.push(a.as_ref().to_os_string());
        }
        self
    }

    /// 设置子进程初始工作目录。
    pub fn current_dir(&mut self, dir: impl Into<PathBuf>) -> &mut Self {
        self.current_dir = Some(dir.into());
        self
    }

    /// 清空继承自父进程的环境变量（仅保留后续通过 [`Self::env`] 显式设置的项）。
    pub fn env_clear(&mut self) -> &mut Self {
        self.env_clear = true;
        self.envs.clear();
        self.env_remove.clear();
        self
    }

    /// 设置或覆盖单个环境变量。
    pub fn env(&mut self, key: impl AsRef<OsStr>, val: impl AsRef<OsStr>) -> &mut Self {
        let k = key.as_ref().to_os_string();
        self.env_remove.remove(&k);
        self.envs.insert(k, val.as_ref().to_os_string());
        self
    }

    /// 移除继承自父进程的指定环境变量。
    pub fn env_remove(&mut self, key: impl AsRef<OsStr>) -> &mut Self {
        let k = key.as_ref().to_os_string();
        self.envs.remove(&k);
        self.env_remove.insert(k);
        self
    }

    /// 设置标准输入重定向模式。
    pub fn stdin(&mut self, mode: StdioMode) -> &mut Self {
        self.stdin = mode;
        self
    }

    /// 设置标准输出重定向模式。
    pub fn stdout(&mut self, mode: StdioMode) -> &mut Self {
        self.stdout = mode;
        self
    }

    /// 设置标准错误重定向模式。
    pub fn stderr(&mut self, mode: StdioMode) -> &mut Self {
        self.stderr = mode;
        self
    }

    /// 设置句柄丢弃时是否自动终止进程树。
    pub fn kill_on_drop(&mut self, kill: bool) -> &mut Self {
        self.kill_on_drop = kill;
        self
    }
}

/// 启动受管子进程失败的原因。
#[derive(Debug, thiserror::Error)]
pub enum SpawnError {
    /// 沙盒策略或操作系统隔离原语配置失败。
    #[error(transparent)]
    Sandbox(#[from] Error),
    /// 操作系统创建进程失败。
    #[error(transparent)]
    Process(#[from] io::Error),
}

/// 子进程异步标准输入写入端。
#[derive(Debug)]
pub struct ChildStdin {
    #[cfg(unix)]
    pub(crate) inner: tokio::process::ChildStdin,
    #[cfg(windows)]
    pub(crate) inner: tokio::fs::File,
    #[cfg(not(any(unix, windows)))]
    pub(crate) inner: tokio::process::ChildStdin,
}

impl AsyncWrite for ChildStdin {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 子进程异步标准输出读取端。
#[derive(Debug)]
pub struct ChildStdout {
    #[cfg(unix)]
    pub(crate) inner: tokio::process::ChildStdout,
    #[cfg(windows)]
    pub(crate) inner: tokio::fs::File,
    #[cfg(not(any(unix, windows)))]
    pub(crate) inner: tokio::process::ChildStdout,
}

impl AsyncRead for ChildStdout {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

/// 子进程异步标准错误读取端。
#[derive(Debug)]
pub struct ChildStderr {
    #[cfg(unix)]
    pub(crate) inner: tokio::process::ChildStderr,
    #[cfg(windows)]
    pub(crate) inner: tokio::fs::File,
    #[cfg(not(any(unix, windows)))]
    pub(crate) inner: tokio::process::ChildStderr,
}

impl AsyncRead for ChildStderr {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

/// 受管的插件子进程（Unix 绑定独立进程组；Windows 绑定带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的独立 Job Object）。
#[derive(Debug)]
pub struct Child {
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
    #[cfg(unix)]
    inner: UnixChild,
    #[cfg(windows)]
    inner: crate::windows::WinChild,
    #[cfg(not(any(unix, windows)))]
    inner: tokio::process::Child,
}

#[cfg(unix)]
#[derive(Debug)]
struct UnixChild {
    child: tokio::process::Child,
    pgid: Option<i32>,
    kill_on_drop: bool,
}

#[cfg(unix)]
impl Drop for UnixChild {
    fn drop(&mut self) {
        if self.kill_on_drop
            && matches!(self.child.try_wait(), Ok(None))
            && let Some(pgid) = self.pgid
        {
            // SAFETY: `pgid` 为子进程创建时以 `process_group(0)` 建立的自身正整数进程组号，向 `-pgid` 发送 `SIGKILL` 仅终止该子进程组。
            let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
    }
}

impl Child {
    /// 返回仍在运行时的操作系统进程 PID；已收割退出状态后可能返回 `None`。
    pub fn id(&self) -> Option<u32> {
        #[cfg(unix)]
        {
            self.inner.child.id()
        }
        #[cfg(windows)]
        {
            self.inner.id()
        }
        #[cfg(not(any(unix, windows)))]
        {
            self.inner.id()
        }
    }

    /// 非阻塞查询子进程是否已退出。
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        #[cfg(unix)]
        {
            let res = self.inner.child.try_wait()?;
            if res.is_some() {
                self.inner.pgid = None;
            }
            Ok(res)
        }
        #[cfg(windows)]
        {
            self.inner.try_wait()
        }
        #[cfg(not(any(unix, windows)))]
        {
            self.inner.try_wait()
        }
    }

    /// 异步等待子进程退出并返回退出状态。
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        #[cfg(unix)]
        {
            let res = self.inner.child.wait().await;
            if res.is_ok() {
                self.inner.pgid = None;
            }
            res
        }
        #[cfg(windows)]
        {
            self.inner.wait().await
        }
        #[cfg(not(any(unix, windows)))]
        {
            self.inner.wait().await
        }
    }

    /// 强制终止整个子进程树（Unix 向独立进程组发 `SIGKILL`，Windows 调用 `TerminateJobObject`）并等待至多 `wait_limit`。
    pub async fn terminate_tree(&mut self, wait_limit: Duration) {
        drop(self.stdin.take());
        #[cfg(unix)]
        {
            if let Some(pgid) = self.inner.pgid {
                // SAFETY: `pgid` 为该子进程组的组长正 PID，向 `-pgid` 发送 `SIGKILL` 终止整组进程。
                let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) };
            }
            let _ = self.inner.child.start_kill();
            let _ = tokio::time::timeout(wait_limit, self.inner.child.wait()).await;
            self.inner.pgid = None;
        }
        #[cfg(windows)]
        {
            self.inner.terminate_tree(wait_limit).await;
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = self.inner.start_kill();
            let _ = tokio::time::timeout(wait_limit, self.inner.wait()).await;
        }
    }

    /// 同步强制终止整个子进程树并等待至多 `wait_limit`（供无异步运行时上下文下的 `Drop` 兜底使用）。
    pub fn terminate_tree_sync(&mut self, wait_limit: Duration) {
        drop(self.stdin.take());
        #[cfg(unix)]
        {
            if let Some(pgid) = self.inner.pgid {
                // SAFETY: `pgid` 为该子进程组的组长正 PID，向 `-pgid` 发送 `SIGKILL` 终止整组进程。
                let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) };
            }
            let _ = self.inner.child.start_kill();
            let deadline = std::time::Instant::now() + wait_limit;
            loop {
                if matches!(self.inner.child.try_wait(), Ok(Some(_)) | Err(_)) {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            self.inner.pgid = None;
        }
        #[cfg(windows)]
        {
            self.inner.terminate_tree_sync(wait_limit);
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = wait_limit;
            let _ = self.inner.start_kill();
        }
    }

    /// 关闭标准输入，并发读完标准输出与标准错误并等待子进程退出。
    pub async fn wait_with_output(mut self) -> io::Result<Output> {
        drop(self.stdin.take());
        let mut out_pipe = self.stdout.take();
        let mut err_pipe = self.stderr.take();
        let read_out = async {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = out_pipe {
                pipe.read_to_end(&mut buf).await?;
            }
            Ok::<Vec<u8>, io::Error>(buf)
        };
        let read_err = async {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = err_pipe {
                pipe.read_to_end(&mut buf).await?;
            }
            Ok::<Vec<u8>, io::Error>(buf)
        };
        let (stdout, stderr, status) = tokio::try_join!(read_out, read_err, self.wait())?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }
}

/// 按 `spec` 启动受管子进程，并在提供 `policy` 时施加操作系统级沙盒隔离。
///
/// - **Unix**：创建独立进程组（`process_group(0)`）；提供 `policy` 时调用 [`crate::apply`] 挂载 Seatbelt / Landlock。
/// - **Windows**：无论 `policy` 是否为 `Some`，均绑定带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的独立 Job Object，
///   使用 `CREATE_SUSPENDED` → `AssignProcessToJobObject` → `ResumeThread` 无竞态顺序，并通过
///   `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 仅显式继承标准流管道；提供 `policy` 时额外施加路径最小 DACL、Low IL 标签与受限主令牌。
pub fn spawn(spec: &SpawnSpec, policy: Option<&Policy>) -> Result<Child, SpawnError> {
    spawn_platform(spec, policy)
}

#[cfg(unix)]
fn spawn_platform(spec: &SpawnSpec, policy: Option<&Policy>) -> Result<Child, SpawnError> {
    use std::process::Stdio;

    let mut cmd = tokio::process::Command::new(&spec.program);
    cmd.process_group(0);
    cmd.args(&spec.args);
    if let Some(ref cwd) = spec.current_dir {
        cmd.current_dir(cwd);
    }
    if spec.env_clear {
        cmd.env_clear();
    } else {
        for key in &spec.env_remove {
            cmd.env_remove(key);
        }
    }
    for (k, v) in &spec.envs {
        cmd.env(k, v);
    }
    cmd.stdin(match spec.stdin {
        StdioMode::Piped => Stdio::piped(),
        StdioMode::Null => Stdio::null(),
    });
    cmd.stdout(match spec.stdout {
        StdioMode::Piped => Stdio::piped(),
        StdioMode::Null => Stdio::null(),
    });
    cmd.stderr(match spec.stderr {
        StdioMode::Piped => Stdio::piped(),
        StdioMode::Null => Stdio::null(),
    });
    cmd.kill_on_drop(spec.kill_on_drop);

    if let Some(policy) = policy {
        crate::apply(&mut cmd, policy)?;
    }

    let mut child = cmd.spawn()?;
    let pgid = child.id().and_then(|pid| i32::try_from(pid).ok());
    let stdin = child.stdin.take().map(|inner| ChildStdin { inner });
    let stdout = child.stdout.take().map(|inner| ChildStdout { inner });
    let stderr = child.stderr.take().map(|inner| ChildStderr { inner });

    Ok(Child {
        stdin,
        stdout,
        stderr,
        inner: UnixChild {
            child,
            pgid,
            kill_on_drop: spec.kill_on_drop,
        },
    })
}

#[cfg(windows)]
fn spawn_platform(spec: &SpawnSpec, policy: Option<&Policy>) -> Result<Child, SpawnError> {
    let spawned = crate::windows::spawn(spec, policy)?;
    Ok(Child {
        stdin: spawned.stdin.map(|inner| ChildStdin { inner }),
        stdout: spawned.stdout.map(|inner| ChildStdout { inner }),
        stderr: spawned.stderr.map(|inner| ChildStderr { inner }),
        inner: spawned.child,
    })
}

#[cfg(not(any(unix, windows)))]
fn spawn_platform(spec: &SpawnSpec, policy: Option<&Policy>) -> Result<Child, SpawnError> {
    use std::process::Stdio;

    if policy.is_some() {
        let crate::Support::Unsupported(reason) = crate::support() else {
            unreachable!("其他平台不会返回 Supported");
        };
        return Err(SpawnError::Sandbox(Error::Unsupported(reason)));
    }
    let mut cmd = tokio::process::Command::new(&spec.program);
    cmd.args(&spec.args);
    if let Some(ref cwd) = spec.current_dir {
        cmd.current_dir(cwd);
    }
    if spec.env_clear {
        cmd.env_clear();
    } else {
        for key in &spec.env_remove {
            cmd.env_remove(key);
        }
    }
    for (k, v) in &spec.envs {
        cmd.env(k, v);
    }
    cmd.stdin(match spec.stdin {
        StdioMode::Piped => Stdio::piped(),
        StdioMode::Null => Stdio::null(),
    });
    cmd.stdout(match spec.stdout {
        StdioMode::Piped => Stdio::piped(),
        StdioMode::Null => Stdio::null(),
    });
    cmd.stderr(match spec.stderr {
        StdioMode::Piped => Stdio::piped(),
        StdioMode::Null => Stdio::null(),
    });
    cmd.kill_on_drop(spec.kill_on_drop);
    let mut child = cmd.spawn()?;
    let stdin = child.stdin.take().map(|inner| ChildStdin { inner });
    let stdout = child.stdout.take().map(|inner| ChildStdout { inner });
    let stderr = child.stderr.take().map(|inner| ChildStderr { inner });
    Ok(Child {
        stdin,
        stdout,
        stderr,
        inner: child,
    })
}
