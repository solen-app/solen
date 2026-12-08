//! 随应用带的运行时：裁过的 Python（python-build-standalone 去掉 Tcl/Tk、头文件等，tar 经 zstd 压缩，带 pip）与
//! QuickJS-NG（单个可执行文件）。构建时由 scripts/runtime.py 备好、打进应用；第一次装插件时解进插件目录的 `runtime/`
//! （见 [`crate::install::Home`]），不联网。它们随应用一起发版时换。

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::archive;
use crate::install::{InstallError, rename_dir};
use crate::manifest::RuntimeKind;

/// 随应用带的一样运行时。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundled {
    /// 认出这一份的名字，进目录名（`<名>-<id>`）：换了内容即换了名字。只含字母、数字、`.`、`-`、`+`
    pub id: String,
    /// Python 为 tar 经 zstd 压缩（条目以 `python/` 开头），QuickJS-NG 为可执行文件本身
    pub bytes: Cow<'static, [u8]>,
    /// 解开后可执行文件相对于目录的路径，以 `/` 分隔
    pub executable: String,
}

/// 本平台随应用带的 Python 与 QuickJS-NG。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle {
    pub python: Bundled,
    pub quickjs: Bundled,
}

impl Bundle {
    fn each(&self) -> [(RuntimeKind, &Bundled); 2] {
        [
            (RuntimeKind::Python, &self.python),
            (RuntimeKind::QuickJs, &self.quickjs),
        ]
    }

    /// `kind` 解出后的目录名。
    pub(crate) fn dir_name(&self, kind: RuntimeKind) -> String {
        let bundled = match kind {
            RuntimeKind::Python => &self.python,
            RuntimeKind::QuickJs => &self.quickjs,
        };
        format!("{}-{}", kind.as_str(), bundled.id)
    }

    /// 各运行时解出后在 `dir`（插件目录的 `runtime/`）下的可执行文件；不看在不在。
    pub(crate) fn paths(&self, dir: &Path) -> BTreeMap<RuntimeKind, PathBuf> {
        self.each()
            .into_iter()
            .map(|(kind, bundled)| {
                (
                    kind,
                    relative(&dir.join(self.dir_name(kind)), &bundled.executable),
                )
            })
            .collect()
    }

    /// 把各运行时解进 `dir`：可执行文件不在、或 `again`（重装插件时：文件可能被杀毒软件隔离了一部分）时解出来，先解到
    /// `staging` 下，就位了才把旧的挪进 `staging`（之后随它清掉）。阻塞，调用方放在阻塞线程上，同一时刻只有一个在做。
    pub(crate) fn unpack(
        &self,
        dir: &Path,
        staging: &Path,
        again: bool,
    ) -> Result<(), InstallError> {
        let disk = |path: &Path, error: &dyn std::fmt::Display| {
            InstallError::Disk(format!("{}：{error}", path.display()))
        };
        for (kind, bundled) in self.each() {
            let name = self.dir_name(kind);
            let target = dir.join(&name);
            if !again && relative(&target, &bundled.executable).is_file() {
                continue;
            }
            let fresh = staging.join(&name);
            std::fs::create_dir_all(&fresh).map_err(|error| disk(&fresh, &error))?;
            match kind {
                RuntimeKind::Python => archive::unpack_tar_zst(&bundled.bytes, &fresh).map_err(
                    |error| match error {
                        archive::UnpackError::Disk(reason) => InstallError::Disk(reason),
                        archive::UnpackError::Content(reason) => {
                            InstallError::Unsupported(format!("随应用带的 Python 解不开：{reason}"))
                        }
                    },
                )?,
                RuntimeKind::QuickJs => {
                    write_executable(&relative(&fresh, &bundled.executable), &bundled.bytes)?;
                }
            }
            // 构建时核对过包里有它：解出来就没了是本机的事（被杀毒软件隔离、删了）
            if !relative(&fresh, &bundled.executable).is_file() {
                return Err(InstallError::Disk(format!(
                    "解出来的 {name} 里没有 {}：可能被杀毒软件隔离了，把 {} 加进例外后重装",
                    bundled.executable,
                    dir.display()
                )));
            }
            std::fs::create_dir_all(dir).map_err(|error| disk(dir, &error))?;
            if target.exists() {
                let old = staging.join(format!("{name}.old"));
                rename_dir(&target, &old).map_err(|error| disk(&target, &error))?;
            }
            rename_dir(&fresh, &target).map_err(|error| disk(&target, &error))?;
        }
        Ok(())
    }
}

/// `dir` 下以 `/` 分隔的相对路径 `path`。
fn relative(dir: &Path, path: &str) -> PathBuf {
    path.split('/')
        .fold(dir.to_path_buf(), |dir, part| dir.join(part))
}

/// 把 `bytes` 写成可执行文件 `path`（Unix 上权限 0o755）。
fn write_executable(path: &Path, bytes: &[u8]) -> Result<(), InstallError> {
    let disk = |error: std::io::Error| InstallError::Disk(format!("{}：{error}", path.display()));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(disk)?;
    }
    std::fs::write(path, bytes).map_err(disk)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).map_err(disk)?;
    }
    Ok(())
}
