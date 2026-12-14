//! 插件的安装：插件目录的布局、包的取得与解开、依赖库的下载核对与离线安装、`hello` 自检、版本目录的放上与清扫。
//! 不认识任何特定插件，不知道任务与存储；下载经调用方给的 [`Fetch`]（经应用的代理、能续传）。
//!
//! 插件目录（`root` 下）：
//! - `runtime/<python|quickjs>-<id>/`：解出来的随应用带的运行时（见 [`Bundle`]）
//! - `sdk/`：插件的 Python 辅助模块（见 [`crate::materialize_sdk`]）
//! - `wheels/<SHA-256>/<文件名>`：核对过的依赖库（与下到一半的、续传用的），更新时没变的不重下
//! - `packages/`：下到一半与下好了的插件包
//! - `staging/<名>/`：装到一半的：`package/`（插件包解开的）、`site/`（依赖库装进的）、自检用的数据与缓存目录
//! - `installed/<编号>/v<版本>-<纳秒>/`：一个装好的版本（`package/` 与有依赖时的 `site/`），放上之后不再改名、不再
//!   改动：在跑的进程读的总是它自己那一版；`installed/<编号>/data/`、`cache/`：插件的数据与缓存目录，换版本时保留
//!
//! 哪些版本留着由调用方记（存储里）；[`Home::sweep`] 删掉别的、`staging/`、`packages/` 与不再用到的依赖库，在没有
//! 插件进程在跑时（应用启动时）调。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncReadExt as _;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::archive::{self, UnpackError};
use crate::compat::{HostCompat, IncompatReason};
use crate::lock::{LOCK_FILE, Lock, TARGET, Wheel};
use crate::manifest::{LoadError, LoadedPlugin, ManifestError, RuntimeKind};
use crate::multiplex::{SlotGateRegistry, SlotKey};
use crate::protocol::{HelloAck, PluginError};
use crate::runner::{Runner, RunnerConfig, clean_spawn_spec};
use crate::runtime::Bundle;
use crate::ui::account_dir_key;

/// pip 离线安装最多多久：不联网，只解包。
const PIP_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// 自检（`hello`）最多多久。
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// 命令的错误输出最多留多少字节写进错误信息：出错时末尾是原因。
const STDERR_TAIL: usize = 4096;
/// 目录被别的进程暂时占着、改不了名时最多等多久（见 [`rename_dir`]）：杀毒软件扫完刚写出的文件就放开，虚拟机里
/// 慢一些；过了这么久还占着当作一直被占，报错。
const HELD_PATIENCE: Duration = Duration::from_secs(30);

/// 装箱的 future（[`Fetch`] 要对象安全）。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 下载一个文件的请求。
pub struct FetchRequest<'a> {
    pub url: &'a Url,
    /// 下到这里：写完才出现在这个位置；它旁边可以放续传用的东西
    pub dest: &'a Path,
    /// 内容的 SHA-256：同一内容换了地址（签名地址每次不同）也续传；不知道时为 None
    pub sha256: Option<&'a str>,
    /// 这次下了的、总的字节
    pub progress: &'a (dyn Fn(u64, Option<u64>) + Sync),
    pub cancel: &'a CancellationToken,
}

/// 下载没成。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    Cancelled,
    /// 原因；`retryable` 为原样再试可能就好（网络与服务器的临时故障）
    Failed {
        message: String,
        retryable: bool,
    },
}

/// 下载文件：经应用的代理、能续传。
pub trait Fetch: Send + Sync {
    fn fetch<'a>(&'a self, request: FetchRequest<'a>) -> BoxFuture<'a, Result<(), FetchError>>;
}

/// 安装进行到哪一步。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStage {
    /// 开始了、还没到下面任一步；或在等这个插件在做的另一次安装做完
    Preparing,
    /// 把随应用带的运行时解出来
    Runtime,
    /// 下载或复制插件包
    Package,
    /// 下载依赖库
    Dependencies,
    /// 把依赖库装进插件自己的目录
    Setup,
    /// 自检
    Checking,
}

/// 安装的进度：`bytes`、`total` 为这一步要下载的字节（不下载的步骤为 0 与 None）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallProgress {
    pub stage: InstallStage,
    pub bytes: u64,
    pub total: Option<u64>,
}

impl InstallProgress {
    pub fn at(stage: InstallStage) -> InstallProgress {
        InstallProgress {
            stage,
            bytes: 0,
            total: None,
        }
    }
}

/// 装插件没成。没成的什么也不留（装到一半的在 `staging/` 里，随即或下次启动时删掉）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InstallError {
    /// 下载没成：下的是什么与原因
    #[error("下载{what}失败：{message}")]
    Download {
        what: String,
        message: String,
        retryable: bool,
    },
    /// 下到的与该有的不符（已删掉，再试即重新下载）
    #[error("{what}与记录的不符（应为 {expected}，下到的是 {actual}）")]
    Mismatch {
        what: String,
        expected: String,
        actual: String,
    },
    /// 插件包不对：解不开、越界的路径与链接、清单或锁定文件不合规定、编号或版本与要装的不符
    #[error("插件包不对：{0}")]
    Package(String),
    /// 插件要求高于当前 Solen 宿主能力（最低版本、协议版本、界面协议或运行时不兼容）
    #[error("插件与当前 Solen 不兼容：{0}")]
    Incompatible(IncompatReason),
    /// 在这台机器上装不了：应用不发布这个平台、没有这个平台的依赖库、清单要的运行时应用没带
    #[error("此平台无法安装：{0}")]
    Unsupported(String),
    /// 本机读写失败
    #[error("{0}")]
    Disk(String),
    /// pip 没把下好的依赖库装上（离线安装，与网络无关）：原因是 pip 错误输出的末尾
    #[error("依赖库没装上：{0}")]
    Pip(String),
    /// 装上的插件自检（`hello`）没过：原因
    #[error("插件自检没过：{0}")]
    Broken(String),
    #[error("已取消")]
    Cancelled,
}

impl InstallError {
    /// 原样再试可能就好：网络与服务器的临时故障，或下到的对不上（已删掉，再试即重新下载）。
    pub fn retryable(&self) -> bool {
        match self {
            InstallError::Download { retryable, .. } => *retryable,
            InstallError::Mismatch { .. } => true,
            InstallError::Package(_)
            | InstallError::Incompatible(_)
            | InstallError::Unsupported(_)
            | InstallError::Disk(_)
            | InstallError::Pip(_)
            | InstallError::Broken(_)
            | InstallError::Cancelled => false,
        }
    }

    fn fetch(what: &str, error: FetchError) -> InstallError {
        match error {
            FetchError::Cancelled => InstallError::Cancelled,
            FetchError::Failed { message, retryable } => InstallError::Download {
                what: what.to_owned(),
                message,
                retryable,
            },
        }
    }

    fn disk(path: &Path, error: &dyn std::fmt::Display) -> InstallError {
        InstallError::Disk(format!("{}：{error}", path.display()))
    }
}

impl From<UnpackError> for InstallError {
    fn from(error: UnpackError) -> InstallError {
        match error {
            UnpackError::Content(reason) => InstallError::Package(reason),
            UnpackError::Disk(reason) => InstallError::Disk(reason),
        }
    }
}

/// 插件包从哪来。
#[derive(Debug, Clone, Copy)]
pub enum Package<'a> {
    /// 插件仓库发布的 zip：清单在根上，大小与 SHA-256 照索引核对
    Release {
        url: &'a Url,
        size: u64,
        sha256: &'a str,
    },
    /// GitHub 的源码包（zip）：里面只有一个顶层目录，插件在它下面的 `path`（以 `/` 分隔，空为顶层目录本身）
    Archive { url: &'a Url, path: &'a str },
    /// 本地目录（复制进来，写插件时用）
    Dir(&'a Path),
}

/// 解开了、读过清单的插件包（在 `staging/` 里）；释放即删掉。
pub struct Staged {
    dir: PathBuf,
    pub plugin: LoadedPlugin,
    /// 清单有 `requires` 时为包里的锁定文件
    pub lock: Option<Lock>,
}

impl Staged {
    /// 这个平台要装的依赖库；没有依赖时为空。
    pub fn wheels(&self) -> Result<Vec<Wheel>, InstallError> {
        let Some(lock) = &self.lock else {
            return Ok(Vec::new());
        };
        let target = TARGET
            .ok_or_else(|| InstallError::Unsupported("应用不发布这个平台的依赖库".to_owned()))?;
        Ok(lock.wheels(target).into_iter().cloned().collect())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // 删不掉的（Windows 上被占着）在下次启动时由 sweep 删
        let _left = std::fs::remove_dir_all(&self.dir);
    }
}

/// 插件目录与随应用带的运行时。
pub struct Home {
    root: PathBuf,
    /// 应用不发布的平台为 None：插件装不了
    bundle: Option<Bundle>,
    /// 当前宿主的兼容能力（安装、回退、加载均在启动插件前据此校验）
    compat: HostCompat,
    /// 解运行时一次只做一个
    unpacking: tokio::sync::Mutex<()>,
    /// 同一个目标文件（共用的 wheel 或包）的并发下载互斥，避免争用续传目录
    downloads: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
    /// 跨 `Runner` 代际全局共享的槽位生命周期互斥锁表
    slot_gates: Arc<SlotGateRegistry>,
}

impl Home {
    pub fn new(root: PathBuf, bundle: Option<Bundle>) -> Home {
        Self::with_compat(root, bundle, HostCompat::current())
    }

    pub fn with_compat(root: PathBuf, bundle: Option<Bundle>, compat: HostCompat) -> Home {
        Home {
            root,
            bundle,
            compat,
            unpacking: tokio::sync::Mutex::new(()),
            downloads: Mutex::new(HashMap::new()),
            slot_gates: Arc::new(SlotGateRegistry::new()),
        }
    }

    pub fn slot_gates(&self) -> &Arc<SlotGateRegistry> {
        &self.slot_gates
    }

    pub fn compat(&self) -> &HostCompat {
        &self.compat
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 有没有随应用带的运行时（没有时插件装不了）。
    pub fn available(&self) -> bool {
        self.bundle.is_some()
    }

    /// 插件的 Python 辅助模块所在的目录。
    pub fn sdk_dir(&self) -> PathBuf {
        self.root.join("sdk")
    }

    fn installed(&self, id: &str) -> PathBuf {
        self.root.join("installed").join(id)
    }

    /// 插件 `id` 的数据目录：换版本时保留，卸载时删。
    pub fn data_dir(&self, id: &str) -> PathBuf {
        self.installed(id).join("data")
    }

    /// 插件 `id` 的缓存目录。
    pub fn cache_dir(&self, id: &str) -> PathBuf {
        self.installed(id).join("cache")
    }

    /// 插件 `id` 的宿主私有下载核验根目录（绝不加入任何子进程沙盒白名单）。
    pub fn verified_dir(&self, id: &str) -> PathBuf {
        self.installed(id).join("verified")
    }

    /// 插件 `id` 下指定任务的宿主私有核验目录 `installed/<id>/verified/task-<task_id>`。
    pub fn verified_task_dir(&self, id: &str, task_id: i64) -> PathBuf {
        self.verified_dir(id).join(format!("task-{task_id}"))
    }

    /// 插件 `id` 装好的版本 `slot` 的目录。
    pub fn slot_dir(&self, id: &str, slot: &str) -> PathBuf {
        self.installed(id).join(slot)
    }

    /// 各运行时的可执行文件（还没解出来时不在）；应用不发布的平台为 None。
    pub fn runtimes(&self) -> Option<BTreeMap<RuntimeKind, PathBuf>> {
        let bundle = self.bundle.as_ref()?;
        Some(bundle.paths(&self.root.join("runtime")))
    }

    /// 这一版应用带的各运行时可执行文件是否都已在磁盘上就位。
    pub fn runtimes_present(&self) -> bool {
        self.runtimes()
            .is_some_and(|paths| paths.values().all(|path| path.is_file()))
    }

    /// 确保这一版应用带的运行时已解出（已在时直接返回路径，不在时解包；应用升级换了随带运行时 `id` 后无需重装插件）。
    pub async fn ensure_runtimes(&self) -> Result<BTreeMap<RuntimeKind, PathBuf>, InstallError> {
        if let Some(paths) = self.runtimes()
            && paths.values().all(|path| path.is_file())
        {
            return Ok(paths);
        }
        self.unpack_runtimes(false).await
    }

    /// 把随应用带的运行时解出来（已在的不重解，`again` 时重解：见 [`Bundle`]），返回各运行时的可执行文件。
    pub async fn unpack_runtimes(
        &self,
        again: bool,
    ) -> Result<BTreeMap<RuntimeKind, PathBuf>, InstallError> {
        let bundle = self.bundle.clone().ok_or_else(|| {
            InstallError::Unsupported("应用没有为这个平台带插件的运行时".to_owned())
        })?;
        let _one = self.unpacking.lock().await;
        let runtime = self.root.join("runtime");
        let staging = self.fresh_staging()?;
        let paths = bundle.paths(&runtime);
        let (dir, scratch) = (runtime.clone(), staging.clone());
        let unpacked = blocking(move || bundle.unpack(&dir, &scratch, again)).await;
        blocking_cleanup(move || {
            let _left = std::fs::remove_dir_all(&staging);
        })
        .await;
        unpacked.map(|()| paths)
    }

    /// 读出装好的版本 `slot` 的插件定义（仅校验清单合法性）。
    pub fn load(&self, id: &str, slot: &str) -> Result<LoadedPlugin, ManifestError> {
        LoadedPlugin::load(&self.slot_dir(id, slot).join("package"))
    }

    /// 读出装好的版本 `slot` 的插件定义，并在启动前校验与当前宿主的兼容性。
    pub fn load_for_host(&self, id: &str, slot: &str) -> Result<LoadedPlugin, LoadError> {
        LoadedPlugin::load_for_host(&self.slot_dir(id, slot).join("package"), &self.compat)
    }

    /// 装好的版本 `slot` 的进程管理器的配置：数据与缓存目录是插件 `id` 的，`settings` 为存着的设置项的值。应用不
    /// 发布的平台为 None。
    pub fn runner_config(
        &self,
        plugin: LoadedPlugin,
        slot: &str,
        settings: BTreeMap<String, serde_json::Value>,
        timeout: Duration,
    ) -> Option<RunnerConfig> {
        let id = plugin.manifest.id.clone();
        let site = self.slot_dir(&id, slot).join("site");
        Some(RunnerConfig {
            plugin,
            runtimes: self.runtimes()?,
            site_dir: site.is_dir().then_some(site),
            data_dir: self.data_dir(&id),
            cache_dir: self.cache_dir(&id),
            sdk_dir: self.sdk_dir(),
            settings,
            timeout,
            slot_gates: self.slot_gates.clone(),
            initial_proxy: String::new(),
            initial_speed_limit: None,
        })
    }

    /// `staging/` 下一个新的空目录。
    fn fresh_staging(&self) -> Result<PathBuf, InstallError> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = self.root.join("staging").join(format!(
            "{}-{}",
            nanos(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).map_err(|error| InstallError::disk(&dir, &error))?;
        Ok(dir)
    }

    /// 取来插件包、解开、读清单（含认领文件与正则的校验）；有 `requires` 的读出锁定文件。不装依赖库、不运行插件。
    pub async fn stage(
        &self,
        package: Package<'_>,
        fetch: &dyn Fetch,
        progress: &(dyn Fn(InstallProgress) + Sync),
        cancel: &CancellationToken,
    ) -> Result<Staged, InstallError> {
        let dir = self.fresh_staging()?;
        // 先放进 Staged：之后哪一步出错，释放时都删掉
        let unpacked = dir.join("unpacked");
        let report = |bytes, total| {
            progress(InstallProgress {
                stage: InstallStage::Package,
                bytes,
                total,
            });
        };
        progress(InstallProgress::at(InstallStage::Package));
        let root = match package {
            Package::Release { url, size, sha256 } => {
                let file = self.root.join("packages").join(format!("{sha256}.zip"));
                let download = Download {
                    url,
                    path: &file,
                    sha256,
                    size: Some(size),
                    what: "插件包",
                };
                let fetched = self.fetch_checked(fetch, download, &report, cancel).await;
                cleanup_on_error(fetched, &dir).await?;
                let into = unpacked.clone();
                let unzipped = blocking(move || {
                    std::fs::create_dir_all(&into)
                        .map_err(|error| InstallError::disk(&into, &error))?;
                    archive::unpack_zip(&file, &into).map_err(InstallError::from)
                })
                .await;
                cleanup_on_error(unzipped, &dir).await?;
                unpacked
            }
            Package::Archive { url, path } => {
                let file = dir.join("archive.zip");
                let fetched = fetch
                    .fetch(FetchRequest {
                        url,
                        dest: &file,
                        sha256: None,
                        progress: &report,
                        cancel,
                    })
                    .await
                    .map_err(|error| InstallError::fetch("插件包", error));
                cleanup_on_error(fetched, &dir).await?;
                let (into, sub) = (unpacked.clone(), path.to_owned());
                let found = blocking(move || {
                    std::fs::create_dir_all(&into)
                        .map_err(|error| InstallError::disk(&into, &error))?;
                    archive::unpack_zip(&file, &into)?;
                    archive_root(&into, &sub)
                })
                .await;
                cleanup_on_error(found, &dir).await?
            }
            Package::Dir(from) => {
                let (from, into) = (from.to_path_buf(), unpacked.clone());
                let copied =
                    blocking(move || archive::copy_dir(&from, &into).map_err(InstallError::from))
                        .await;
                cleanup_on_error(copied, &dir).await?;
                unpacked
            }
        };
        if cancel.is_cancelled() {
            blocking_cleanup(move || {
                let _left = std::fs::remove_dir_all(&dir);
            })
            .await;
            return Err(InstallError::Cancelled);
        }
        let package_dir = dir.join("package");
        let compat = self.compat.clone();
        let read = blocking({
            let package_dir = package_dir.clone();
            move || {
                rename_blocking(&root, &package_dir)?;
                let plugin = LoadedPlugin::load_for_host(&package_dir, &compat).map_err(
                    |error| match error {
                        LoadError::Incompatible(reason) => InstallError::Incompatible(reason),
                        LoadError::Manifest(err) => InstallError::Package(err.0),
                    },
                )?;
                let lock = if plugin.manifest.requires.is_empty() {
                    None
                } else {
                    let path = package_dir.join(LOCK_FILE);
                    if !path.is_file() {
                        return Err(InstallError::Package(format!(
                            "清单声明了 requires，包里却没有 {LOCK_FILE}"
                        )));
                    }
                    Some(Lock::read(&path).map_err(|error| InstallError::Package(error.0))?)
                };
                Ok((plugin, lock))
            }
        })
        .await;
        let (plugin, lock) = cleanup_on_error(read, &dir).await?;
        Ok(Staged { dir, plugin, lock })
    }

    /// 装完 `staged`：下载依赖库（各照锁定文件的大小与 SHA-256 核对，已有的不重下）、用随带的 Python 离线装进插件自己
    /// 的目录、起它跑 `hello`（在临时的数据目录里）、放成一个新的版本目录。返回版本目录的名字；哪一步不成都什么也不
    /// 留。
    pub async fn complete(
        &self,
        staged: Staged,
        again: bool,
        fetch: &dyn Fetch,
        progress: &(dyn Fn(InstallProgress) + Sync),
        cancel: &CancellationToken,
    ) -> Result<String, InstallError> {
        let completed = self
            .complete_in(&staged, again, fetch, progress, cancel)
            .await;
        // 没成时装到一半的（含装了的依赖库）在阻塞线程上删；成了的已改名成版本目录
        cleanup_on_error(completed, &staged.dir).await
    }

    /// [`Home::complete`] 里可能半途失败的部分。
    async fn complete_in(
        &self,
        staged: &Staged,
        again: bool,
        fetch: &dyn Fetch,
        progress: &(dyn Fn(InstallProgress) + Sync),
        cancel: &CancellationToken,
    ) -> Result<String, InstallError> {
        let manifest = &staged.plugin.manifest;
        let declared: BTreeSet<RuntimeKind> = manifest.runtimes.iter().copied().collect();
        progress(InstallProgress::at(InstallStage::Runtime));
        let mut runtimes = self.unpack_runtimes(again).await?;
        runtimes.retain(|kind, _| declared.contains(kind));
        if let Some(missing) = declared.iter().find(|kind| !runtimes.contains_key(kind)) {
            return Err(InstallError::Unsupported(format!(
                "应用没有带运行时 {missing}"
            )));
        }
        let wheels = staged.wheels()?;
        let site = staged.dir.join("site");
        if !wheels.is_empty() {
            let total: u64 = wheels
                .iter()
                .fold(0u64, |acc, wheel| acc.saturating_add(wheel.size));
            let mut done: u64 = 0;
            let mut files = Vec::with_capacity(wheels.len());
            for wheel in &wheels {
                let file = self
                    .root
                    .join("wheels")
                    .join(&wheel.sha256)
                    .join(&wheel.filename);
                let report = |bytes: u64, _total: Option<u64>| {
                    progress(InstallProgress {
                        stage: InstallStage::Dependencies,
                        bytes: done.saturating_add(bytes),
                        total: Some(total),
                    });
                };
                report(0, None);
                let download = Download {
                    url: &wheel.url,
                    path: &file,
                    sha256: &wheel.sha256,
                    size: Some(wheel.size),
                    what: &wheel.filename,
                };
                self.fetch_checked(fetch, download, &report, cancel).await?;
                done = done.saturating_add(wheel.size);
                files.push(file);
            }
            progress(InstallProgress::at(InstallStage::Setup));
            let python = runtimes
                .get(&RuntimeKind::Python)
                .expect("清单的 runtimes 必有 python，上面核对过应用带着");
            let mut pip = clean_spawn_spec(python);
            pip.args(pip_args(&site)).args(&files);
            run(pip, PIP_TIMEOUT, cancel)
                .await
                .map_err(|error| match error {
                    Ran::Cancelled => InstallError::Cancelled,
                    Ran::Failed(reason) => InstallError::Pip(reason),
                })?;
        }
        progress(InstallProgress::at(InstallStage::Checking));
        let config = RunnerConfig {
            plugin: staged.plugin.clone(),
            runtimes,
            site_dir: site.is_dir().then(|| site.clone()),
            data_dir: staged.dir.join("check-data"),
            cache_dir: staged.dir.join("check-cache"),
            sdk_dir: self.sdk_dir(),
            settings: BTreeMap::new(),
            timeout: CHECK_TIMEOUT,
            slot_gates: Arc::new(SlotGateRegistry::new()),
            initial_proxy: String::new(),
            initial_speed_limit: None,
        };
        hello(config, cancel).await?;
        // 放成版本目录：只留包与依赖库
        static SLOT_SEQ: AtomicU64 = AtomicU64::new(0);
        let id = manifest.id.clone();
        let slot = format!(
            "v{}-{}-{}",
            manifest.version,
            nanos(),
            SLOT_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let target = self.slot_dir(&id, &slot);
        let from = staged.dir.clone();
        blocking(move || {
            for scratch in ["check-data", "check-cache", "unpacked", "archive.zip"] {
                let path = from.join(scratch);
                if path.is_dir() {
                    std::fs::remove_dir_all(&path)
                        .map_err(|error| InstallError::disk(&path, &error))?;
                } else if path.exists() {
                    std::fs::remove_file(&path)
                        .map_err(|error| InstallError::disk(&path, &error))?;
                }
            }
            let parent = target.parent().expect("版本目录在插件的目录下");
            std::fs::create_dir_all(parent).map_err(|error| InstallError::disk(parent, &error))?;
            if let Some(installed_root) = parent.parent() {
                solen_sandbox::restrict_path_to_current_user(installed_root)
                    .map_err(|error| InstallError::disk(installed_root, &error))?;
            }
            solen_sandbox::restrict_path_to_current_user(parent)
                .map_err(|error| InstallError::disk(parent, &error))?;
            rename_blocking(&from, &target)
        })
        .await?;
        Ok(slot)
    }

    /// 起装好的版本 `slot` 跑一次 `hello`（换回上一版之前先校验平台支持与当前宿主兼容，通过后再解运行时并自检）；
    /// 使用独立隔离临时目录执行自检，避免触碰在线常驻进程持有的真实 `data/` 目录与排他文件锁。
    pub async fn check(
        &self,
        id: &str,
        slot: &str,
        cancel: &CancellationToken,
    ) -> Result<HelloAck, InstallError> {
        if !self.available() {
            return Err(InstallError::Unsupported(
                "应用没有为这个平台带插件的运行时".to_owned(),
            ));
        }
        let plugin = self.load_for_host(id, slot).map_err(|error| match error {
            LoadError::Incompatible(reason) => InstallError::Incompatible(reason),
            LoadError::Manifest(err) => InstallError::Broken(err.0),
        })?;
        self.ensure_runtimes().await?;
        let mut config = self
            .runner_config(plugin, slot, BTreeMap::new(), CHECK_TIMEOUT)
            .ok_or_else(|| {
                InstallError::Unsupported("应用没有为这个平台带插件的运行时".to_owned())
            })?;
        let temp_check = self.fresh_staging()?;
        config.data_dir = temp_check.join("check-data");
        config.cache_dir = temp_check.join("check-cache");
        config.slot_gates = Arc::new(SlotGateRegistry::new());
        let outcome = hello(config, cancel).await;
        blocking_cleanup(move || {
            let _ = std::fs::remove_dir_all(&temp_check);
        })
        .await;
        outcome
    }

    /// 将已关停的临时登录槽 `ephemeral/<flow>` 原子移交至正式账号目录 `accounts/<account_key>`。
    ///
    /// 调用前临时登录子进程（以及同账号重登时的旧账号子进程）须已关停退出；本方法同时在跨代际槽锁保护下执行：
    /// - 新账号：清空 `cache/ephemeral/<flow>/tmp/` 后，将 `data` 与 `cache` 分别重命名到位；
    /// - 已有同账号重登：采用 `.bak` 崩溃安全三步目录替换更新 `data/accounts/<account_key>`，清理 `cache/ephemeral/<flow>`
    ///   并保留 `cache/accounts/<account_key>/staging/` 下的断点文件、删除其余旧缓存。
    pub async fn commit_ephemeral_account(
        &self,
        plugin_id: &str,
        flow: &str,
        account_id: &str,
    ) -> Result<(), InstallError> {
        let account_key = account_dir_key(account_id);
        let _ephem_guard = self
            .slot_gates
            .evict_and_lock(plugin_id, SlotKey::Login(flow.to_owned()))
            .await;
        let _acct_guard = self
            .slot_gates
            .evict_and_lock(plugin_id, SlotKey::Account(account_key.clone()))
            .await;

        let data_root = self.data_dir(plugin_id);
        let cache_root = self.cache_dir(plugin_id);
        let flow_owned = flow.to_owned();
        blocking(move || {
            let ephem_data = data_root.join("ephemeral").join(&flow_owned);
            let ephem_cache = cache_root.join("ephemeral").join(&flow_owned);
            let accounts_data_parent = data_root.join("accounts");
            let accounts_cache_parent = cache_root.join("accounts");
            let roots = [data_root.as_path(), cache_root.as_path()];

            for (root, path) in [
                (&data_root, &ephem_data),
                (&cache_root, &ephem_cache),
                (&data_root, &accounts_data_parent),
                (&cache_root, &accounts_cache_parent),
            ] {
                solen_sandbox::verify_no_reparse_under(root, path)
                    .map_err(|err| InstallError::disk(path, &err))?;
            }
            for ephem in [&ephem_data, &ephem_cache] {
                if std::fs::symlink_metadata(ephem).is_ok() {
                    solen_sandbox::verify_dir_tree_no_reparse(ephem)
                        .map_err(|err| InstallError::disk(ephem, &err))?;
                }
            }

            solen_sandbox::ensure_verified_dir(&roots, &accounts_data_parent)
                .map_err(|err| InstallError::disk(&accounts_data_parent, &err))?;
            solen_sandbox::ensure_verified_dir(&roots, &accounts_cache_parent)
                .map_err(|err| InstallError::disk(&accounts_cache_parent, &err))?;

            let acct_data = accounts_data_parent.join(&account_key);
            let acct_cache = accounts_cache_parent.join(&account_key);
            solen_sandbox::verify_no_reparse_under(&data_root, &acct_data)
                .map_err(|err| InstallError::disk(&acct_data, &err))?;
            solen_sandbox::verify_no_reparse_under(&cache_root, &acct_cache)
                .map_err(|err| InstallError::disk(&acct_cache, &err))?;
            if std::fs::symlink_metadata(&acct_cache).is_ok() {
                solen_sandbox::verify_dir_tree_no_reparse(&acct_cache)
                    .map_err(|err| InstallError::disk(&acct_cache, &err))?;
            }
            let _ = std::fs::remove_dir_all(ephem_cache.join("tmp"));

            if !acct_data.exists() {
                if ephem_data.is_dir() {
                    rename_blocking(&ephem_data, &acct_data)?;
                } else {
                    std::fs::create_dir_all(&acct_data)
                        .map_err(|err| InstallError::disk(&acct_data, &err))?;
                }
            } else {
                let bak_data = accounts_data_parent.join(format!("{account_key}.bak"));
                if bak_data.exists() {
                    std::fs::remove_dir_all(&bak_data)
                        .map_err(|err| InstallError::disk(&bak_data, &err))?;
                }
                rename_blocking(&acct_data, &bak_data)?;
                let promoted = if ephem_data.is_dir() {
                    rename_blocking(&ephem_data, &acct_data)
                } else {
                    std::fs::create_dir_all(&acct_data)
                        .map_err(|err| InstallError::disk(&acct_data, &err))
                };
                if let Err(err) = promoted {
                    let _rollback = rename_dir(&bak_data, &acct_data);
                    return Err(err);
                }
                let _ = std::fs::remove_dir_all(&bak_data);
            }

            if !acct_cache.exists() {
                if ephem_cache.is_dir() {
                    rename_blocking(&ephem_cache, &acct_cache)?;
                } else {
                    std::fs::create_dir_all(&acct_cache)
                        .map_err(|err| InstallError::disk(&acct_cache, &err))?;
                }
            } else {
                let _ = std::fs::remove_dir_all(&ephem_cache);
                if let Ok(entries) = std::fs::read_dir(&acct_cache) {
                    for entry in entries.flatten() {
                        if entry.file_name().to_string_lossy() != "staging" {
                            let path = entry.path();
                            if path.is_dir() {
                                let _ = std::fs::remove_dir_all(&path);
                            } else {
                                let _ = std::fs::remove_file(&path);
                            }
                        }
                    }
                }
            }
            Ok(())
        })
        .await
    }

    /// 清理已取消、失败或超时的临时登录槽目录 `ephemeral/<flow>`（获取临时槽锁确认进程已退出后执行）。
    pub async fn discard_ephemeral_login(&self, plugin_id: &str, flow: &str) {
        let _guard = self
            .slot_gates
            .evict_and_lock(plugin_id, SlotKey::Login(flow.to_owned()))
            .await;
        let ephem_data = self.data_dir(plugin_id).join("ephemeral").join(flow);
        let ephem_cache = self.cache_dir(plugin_id).join("ephemeral").join(flow);
        blocking_cleanup(move || {
            let _ = std::fs::remove_dir_all(&ephem_data);
            let _ = std::fs::remove_dir_all(&ephem_cache);
        })
        .await;
    }

    /// 删除指定账号的本地会话与缓存目录（获取账号槽锁确认进程已退出后执行）。
    pub async fn remove_account_dirs(&self, plugin_id: &str, account_id: &str) {
        let account_key = account_dir_key(account_id);
        let _guard = self
            .slot_gates
            .evict_and_lock(plugin_id, SlotKey::Account(account_key.clone()))
            .await;
        let acct_data = self.data_dir(plugin_id).join("accounts").join(&account_key);
        let acct_cache = self
            .cache_dir(plugin_id)
            .join("accounts")
            .join(&account_key);
        blocking_cleanup(move || {
            let _ = std::fs::remove_dir_all(&acct_data);
            let _ = std::fs::remove_dir_all(&acct_cache);
        })
        .await;
    }

    /// 删掉插件 `id` 的全部（各版本与数据目录）；删不掉的留给下次启动的 [`Home::sweep`]。
    pub async fn remove(&self, id: &str) {
        let dir = self.installed(id);
        blocking_cleanup(move || {
            let _left = std::fs::remove_dir_all(&dir);
        })
        .await;
    }

    /// 删掉不再用的：`staging/`、`packages/`；`keep` 里没有的插件的目录，与各插件 `keep` 里没有的版本目录（数据、缓存与
    /// 核验目录留着）；`digests` 里没有的依赖库；不是这一版应用带的运行时。在没有插件进程在跑时调用。
    pub async fn sweep(&self, keep: BTreeMap<String, BTreeSet<String>>, digests: BTreeSet<String>) {
        self.sweep_runtime_state(keep, digests, None, None).await;
    }

    /// 应用启动时（无任何插件子进程运行）的完整清扫：包含 [`Home::sweep`] 的全部范围，并额外清理：
    /// 1. `data/ephemeral/`、`cache/ephemeral/` 与各层 `cache/**/tmp/`；
    /// 2. 同账号重登三步替换中断遗留的 `data/accounts/<account_key>.bak`（主目录缺失时原子回滚恢复，并存时删除 `.bak`）；
    /// 3. 已不在 SQLite `plugin_account`（`valid_accounts`）中的孤儿 `accounts/<account_key>` 目录；
    /// 4. 已不在未完成任务集合（`active_task_ids`）中的孤儿 `verified/task-<id>` 与 `staging/task-<id>` 目录。
    pub async fn sweep_runtime_state(
        &self,
        keep: BTreeMap<String, BTreeSet<String>>,
        digests: BTreeSet<String>,
        valid_accounts: Option<BTreeMap<String, BTreeSet<String>>>,
        active_task_ids: Option<BTreeSet<i64>>,
    ) {
        let root = self.root.clone();
        let runtimes: BTreeSet<String> = self
            .bundle
            .as_ref()
            .map(|bundle| {
                [RuntimeKind::Python, RuntimeKind::QuickJs]
                    .into_iter()
                    .map(|kind| bundle.dir_name(kind))
                    .collect()
            })
            .unwrap_or_default();
        let current_sdk_dir = {
            use sha2::{Digest as _, Sha256};
            let digest = Sha256::digest(crate::runner::PYTHON_SDK.as_bytes());
            let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
            format!("sdk-{}", &hex[..12])
        };
        blocking_cleanup(move || {
            for scratch in ["staging", "packages"] {
                let _left = std::fs::remove_dir_all(root.join(scratch));
            }
            let names = |dir: &Path| -> Vec<String> {
                std::fs::read_dir(dir)
                    .map(|entries| {
                        entries
                            .flatten()
                            .map(|entry| entry.file_name().to_string_lossy().into_owned())
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let sweep_task_dirs = |parent: &Path, active: &BTreeSet<i64>| {
                for name in names(parent) {
                    let keep_task = name
                        .strip_prefix("task-")
                        .and_then(|num| num.parse::<i64>().ok())
                        .is_some_and(|tid| active.contains(&tid));
                    if !keep_task {
                        let _left = std::fs::remove_dir_all(parent.join(&name));
                    }
                }
            };

            let sdk = root.join("sdk");
            for name in names(&sdk) {
                if name != current_sdk_dir {
                    let _left = std::fs::remove_dir_all(sdk.join(&name));
                }
            }
            let installed = root.join("installed");
            for id in names(&installed) {
                let dir = installed.join(&id);
                match keep.get(&id) {
                    None => {
                        let _left = std::fs::remove_dir_all(&dir);
                    }
                    Some(slots) => {
                        for name in names(&dir) {
                            if name != "data"
                                && name != "cache"
                                && name != "verified"
                                && !slots.contains(&name)
                            {
                                let _left = std::fs::remove_dir_all(dir.join(&name));
                            }
                        }

                        let data_dir = dir.join("data");
                        let cache_dir = dir.join("cache");
                        let verified_dir = dir.join("verified");

                        let _ = std::fs::remove_dir_all(data_dir.join("ephemeral"));
                        let _ = std::fs::remove_dir_all(cache_dir.join("ephemeral"));
                        for tmp_parent in [
                            cache_dir.clone(),
                            cache_dir.join("anonymous"),
                            cache_dir.join("shared"),
                        ] {
                            let _ = std::fs::remove_dir_all(tmp_parent.join("tmp"));
                        }

                        let data_accounts = data_dir.join("accounts");
                        for acct_entry in names(&data_accounts) {
                            if let Some(stem) = acct_entry.strip_suffix(".bak") {
                                let bak_path = data_accounts.join(&acct_entry);
                                let primary_path = data_accounts.join(stem);
                                if !primary_path.exists() {
                                    let _ = rename_dir(&bak_path, &primary_path);
                                } else {
                                    let _ = std::fs::remove_dir_all(&bak_path);
                                }
                            }
                        }

                        let cache_accounts = cache_dir.join("accounts");
                        for acct_key in names(&cache_accounts) {
                            let _ =
                                std::fs::remove_dir_all(cache_accounts.join(&acct_key).join("tmp"));
                        }

                        if let Some(ref acc_map) = valid_accounts {
                            let allowed_keys: BTreeSet<String> = acc_map
                                .get(&id)
                                .into_iter()
                                .flatten()
                                .map(|aid| account_dir_key(aid))
                                .collect();
                            for base in [&data_accounts, &cache_accounts] {
                                for acct_key in names(base) {
                                    if !allowed_keys.contains(&acct_key) {
                                        let _ = std::fs::remove_dir_all(base.join(&acct_key));
                                    }
                                }
                            }
                        }

                        if let Some(ref active_tids) = active_task_ids {
                            sweep_task_dirs(&verified_dir, active_tids);
                            sweep_task_dirs(&cache_dir.join("staging"), active_tids);
                            for acct_key in names(&cache_accounts) {
                                sweep_task_dirs(
                                    &cache_accounts.join(&acct_key).join("staging"),
                                    active_tids,
                                );
                            }
                        }
                    }
                }
            }
            let wheels = root.join("wheels");
            for digest in names(&wheels) {
                if !digests.contains(&digest) {
                    let _left = std::fs::remove_dir_all(wheels.join(&digest));
                }
            }
            let runtime = root.join("runtime");
            for name in names(&runtime) {
                if !runtimes.contains(&name) {
                    let _left = std::fs::remove_dir_all(runtime.join(&name));
                }
            }
        })
        .await;
    }

    /// 经 `fetch` 下载 `download`：内容的 SHA-256 与（给了时的）大小须相符。目标上已有（之前下好了的）时先核对：对得上
    /// 直接用，对不上删掉重下。下到的对不上时删掉、报 [`InstallError::Mismatch`]。同一目标文件的并发下载互斥：前一个
    /// 下好核对过后，后一个直接命中缓存。
    async fn fetch_checked(
        &self,
        fetch: &dyn Fetch,
        download: Download<'_>,
        report: &(dyn Fn(u64, Option<u64>) + Sync),
        cancel: &CancellationToken,
    ) -> Result<(), InstallError> {
        let Download {
            url,
            path,
            sha256,
            size,
            what,
        } = download;
        let file_lock = {
            let mut map = self.downloads.lock().expect("downloads 锁不会中毒");
            map.retain(|_, lock| Arc::strong_count(lock) > 1);
            map.entry(path.to_path_buf())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _guard = tokio::select! {
            guard = file_lock.lock() => guard,
            () = cancel.cancelled() => return Err(InstallError::Cancelled),
        };
        if path.is_file() {
            let len_ok = match size {
                Some(expected) => tokio::fs::metadata(path)
                    .await
                    .is_ok_and(|meta| meta.len() == expected),
                None => true,
            };
            if len_ok && digest_of(path).await? == sha256 {
                return Ok(());
            }
            remove_file(path).await?;
        }
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| InstallError::disk(parent, &error))?;
        }
        fetch
            .fetch(FetchRequest {
                url,
                dest: path,
                sha256: Some(sha256),
                progress: report,
                cancel,
            })
            .await
            .map_err(|error| InstallError::fetch(what, error))?;
        let length = tokio::fs::metadata(path)
            .await
            .map_err(|error| InstallError::disk(path, &error))?
            .len();
        if let Some(size) = size
            && length != size
        {
            remove_file(path).await?;
            return Err(InstallError::Mismatch {
                what: format!("{what}的大小"),
                expected: size.to_string(),
                actual: length.to_string(),
            });
        }
        let actual = digest_of(path).await?;
        if actual != sha256 {
            remove_file(path).await?;
            return Err(InstallError::Mismatch {
                what: format!("{what}的 SHA-256"),
                expected: sha256.to_owned(),
                actual,
            });
        }
        Ok(())
    }
}

/// 一个要核对的下载。
struct Download<'a> {
    url: &'a Url,
    path: &'a Path,
    /// 小写十六进制
    sha256: &'a str,
    size: Option<u64>,
    /// 下的是什么：写进错误里
    what: &'a str,
}

/// 起插件跑一次 `hello`：起不来、自检报错或回应不合协议为 [`InstallError::Broken`]。
async fn hello(config: RunnerConfig, cancel: &CancellationToken) -> Result<HelloAck, InstallError> {
    let runner = Runner::new(config);
    let checked = runner.hello_check(cancel).await;
    runner.stop_workers().await;
    checked.map_err(|error| match error {
        PluginError::Cancelled => InstallError::Cancelled,
        error => InstallError::Broken(error.to_string()),
    })
}

/// 解开的 GitHub 源码包 `into` 里插件的目录：唯一的顶层目录下的 `path`（空为顶层目录本身）。
fn archive_root(into: &Path, path: &str) -> Result<PathBuf, InstallError> {
    let mut tops = std::fs::read_dir(into)
        .map_err(|error| InstallError::disk(into, &error))?
        .flatten()
        .map(|entry| entry.path());
    let (Some(top), None) = (tops.next(), tops.next()) else {
        return Err(InstallError::Package(
            "源码包里应只有一个顶层目录".to_owned(),
        ));
    };
    let mut root = top;
    if !path.is_empty() {
        crate::manifest::validate_rel_path(path, "插件在仓库里的路径")
            .map_err(|error| InstallError::Package(error.0))?;
        root = path.split('/').fold(root, |dir, part| dir.join(part));
    }
    if !root.is_dir() {
        return Err(InstallError::Package(format!("源码包里没有目录 {path}")));
    }
    Ok(root)
}

/// pip 离线装进 `target` 的参数（后面接各个 wheel 文件）：隔离模式（不读 PYTHON* 与 PIP_* 环境变量、用户的
/// site-packages 与 pip 配置），不联网、不解依赖（依赖已列全）、不用缓存。
fn pip_args(target: &Path) -> Vec<String> {
    let mut args: Vec<String> = [
        "-I",
        "-m",
        "pip",
        "--isolated",
        "install",
        "--no-input",
        "--disable-pip-version-check",
        "--no-cache-dir",
        "--no-color",
        "--progress-bar",
        "off",
        "--no-index",
        "--no-deps",
    ]
    .map(str::to_owned)
    .into();
    args.push("--target".to_owned());
    args.push(target.to_string_lossy().into_owned());
    args
}

/// 子进程没跑成。
enum Ran {
    Cancelled,
    /// 起不来、超时、退出码不为 0：原因（带错误输出的末尾）
    Failed(String),
}

/// 运行 `command` 到结束（在 Windows 上同样绑定带 `KILL_ON_JOB_CLOSE` 的 Job Object）；超过 `timeout` 或 `cancel` 时终止进程树。
async fn run(
    mut command: solen_sandbox::SpawnSpec,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<(), Ran> {
    command
        .stdin(solen_sandbox::StdioMode::Null)
        .stdout(solen_sandbox::StdioMode::Null)
        .stderr(solen_sandbox::StdioMode::Piped)
        .kill_on_drop(true);
    let program = command.program().to_string_lossy().into_owned();
    let mut child = solen_sandbox::spawn(&command, None)
        .map_err(|error| Ran::Failed(format!("{program} 起不来：{error}")))?;
    let mut stderr = child.stderr.take().expect("上面设了 piped");
    let finished = async {
        let mut err = Vec::new();
        let read = stderr.read_to_end(&mut err).await;
        let status = child.wait().await;
        (read.map(|_| err), status)
    };
    let (read, status) = tokio::select! {
        done = tokio::time::timeout(timeout, finished) => match done {
            Ok(done) => done,
            // 超时：丢下 finished 即丢下子进程，kill_on_drop 经进程组 / Job Object 杀掉整个进程树
            Err(_) => return Err(Ran::Failed(format!("{program} 超过 {} 秒没结束", timeout.as_secs()))),
        },
        () = cancel.cancelled() => return Err(Ran::Cancelled),
    };
    let err = read.map_err(|error| Ran::Failed(format!("读 {program} 的输出：{error}")))?;
    let status = status.map_err(|error| Ran::Failed(format!("等 {program} 结束：{error}")))?;
    if !status.success() {
        let text = String::from_utf8_lossy(&err);
        let start = text.len().saturating_sub(STDERR_TAIL);
        let start = (start..text.len())
            .find(|index| text.is_char_boundary(*index))
            .unwrap_or(text.len());
        return Err(Ran::Failed(format!(
            "{program} 失败（{status}）：{}",
            text[start..].trim()
        )));
    }
    Ok(())
}

/// 在阻塞线程上跑 `work`；线程 panic 时原样上抛，运行时正在关闭而未能调度时归为 [`InstallError::Cancelled`]。
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, InstallError> + Send + 'static,
) -> Result<T, InstallError> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => Err(InstallError::Cancelled),
    }
}

/// 在阻塞线程上做清理 `work`；线程 panic 时原样上抛，运行时正在关闭而未能调度时留给下次启动的 [`Home::sweep`]。
async fn blocking_cleanup(work: impl FnOnce() + Send + 'static) {
    if let Err(error) = tokio::task::spawn_blocking(work).await
        && error.is_panic()
    {
        std::panic::resume_unwind(error.into_panic());
    }
}

/// `result` 出错时删掉 `dir`（装到一半的）再报出。
async fn cleanup_on_error<T>(
    result: Result<T, InstallError>,
    dir: &Path,
) -> Result<T, InstallError> {
    if result.is_err() {
        let dir = dir.to_path_buf();
        blocking_cleanup(move || {
            let _left = std::fs::remove_dir_all(&dir);
        })
        .await;
    }
    result
}

async fn digest_of(path: &Path) -> Result<String, InstallError> {
    let path = path.to_path_buf();
    blocking(move || archive::sha256_of(&path).map_err(|error| InstallError::disk(&path, &error)))
        .await
}

async fn remove_file(path: &Path) -> Result<(), InstallError> {
    tokio::fs::remove_file(path)
        .await
        .map_err(|error| InstallError::disk(path, &error))
}

/// 现在的 Unix 纳秒：版本目录与临时目录的名字里用，同一进程里先后取的不重复（够细）。
fn nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos())
}

/// [`rename_dir`] 的错误写成 [`InstallError`]。
fn rename_blocking(from: &Path, to: &Path) -> Result<(), InstallError> {
    rename_dir(from, to).map_err(|error| {
        if held(&error) {
            InstallError::Disk(format!(
                "{}：{error}；等了 {} 秒仍改不了名，多为里面的文件被杀毒软件等程序占着",
                from.display(),
                HELD_PATIENCE.as_secs()
            ))
        } else {
            InstallError::disk(from, &error)
        }
    })
}

/// 把目录 `from` 改名为 `to`（阻塞）。Windows 上目录里只要有文件被别的进程开着，整个目录就改不了名；刚写出的文件常被
/// 杀毒软件开着扫一阵：这时隔一会儿再试（50 毫秒起翻倍，至多隔 1 秒），至多等 [`HELD_PATIENCE`]，之后报最后一次的
/// 错误。
pub(crate) fn rename_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + HELD_PATIENCE;
    let mut pause = Duration::from_millis(50);
    loop {
        match std::fs::rename(from, to) {
            Err(error) if held(&error) && std::time::Instant::now() + pause < deadline => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_secs(1));
            }
            renamed => return renamed,
        }
    }
}

/// 改名失败是因为被别的进程占着：Windows 的 ERROR_ACCESS_DENIED（目录里有文件开着）与 ERROR_SHARING_VIOLATION。别的
/// 平台没有这种占用。
fn held(error: &std::io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pip_installs_offline_into_the_target() {
        let args = pip_args(Path::new("/c/staging/site"));
        let joined = args.join(" ");
        assert!(
            joined.starts_with("-I -m pip --isolated install "),
            "{joined}"
        );
        for part in ["--no-index", "--no-deps", "--target /c/staging/site"] {
            assert!(joined.contains(part), "缺 {part}：{joined}");
        }
        assert!(!joined.contains("--proxy") && !joined.contains("--index-url"));
    }

    /// Windows 上目录里有文件开着时整个目录改不了名，错误认作被占着；文件关上后，等着的改名接着成功。
    #[cfg(windows)]
    #[test]
    fn renaming_a_held_dir_waits_until_released() {
        let root = std::env::temp_dir().join(format!("solen-plugin-held-{}", std::process::id()));
        let _fresh = std::fs::remove_dir_all(&root);
        let (from, to) = (root.join("staging"), root.join("target"));
        std::fs::create_dir_all(&from).expect("建得了临时目录");
        let open = std::fs::File::create(from.join("module.pyd")).expect("写得了临时文件");
        let blocked = std::fs::rename(&from, &to).expect_err("目录里有文件开着时改不了名");
        assert!(held(&blocked), "{blocked}");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(open);
        });
        rename_dir(&from, &to).expect("文件关上后改得了名");
        release.join().expect("关文件的线程不会 panic");
        assert!(to.join("module.pyd").is_file());
        std::fs::remove_dir_all(&root).expect("删得了临时目录");
    }
}
