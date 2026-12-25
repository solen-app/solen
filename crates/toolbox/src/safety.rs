//! 数据完整性与路径安全防护：
//! - 严禁读写非普通文件（目录、FIFO、设备文件）；
//! - 严禁覆盖任何输入文件（按物理 inode / 文件句柄比对，穿透符号链接）；
//! - 严禁静默覆盖已存在的目标文件（支持 `AutoNumber` 自动编号或 `Fail` 拒绝）；
//! - 写出全程使用同目录 `.solen-tmp-<随机十六进制>.<扩展名>` 临时文件，失败或取消即删除；
//! - 终验通过后采用无覆盖原子落盘发布最终文件。

use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use crate::error::ToolboxError;
use crate::types::ConflictPolicy;

/// 临时文件统一前缀。
pub const TEMP_PREFIX: &str = ".solen-tmp-";
/// 自动编号最大尝试次数。
const MAX_AUTO_NUMBER: u32 = 9999;

/// 校验本地输入文件：必须存在且解析符号链接后为普通文件（防止打开目录或 FIFO 阻塞）。
pub fn validate_regular_input(path: &Path) -> Result<u64, ToolboxError> {
    if !path.is_absolute() && path.as_os_str().is_empty() {
        return Err(ToolboxError::InvalidPath {
            path: path.to_path_buf(),
            reason: "路径为空".to_owned(),
        });
    }
    let meta = fs::metadata(path).map_err(|e| ToolboxError::io("读取输入文件", path, e))?;
    if !meta.is_file() {
        return Err(ToolboxError::InvalidPath {
            path: path.to_path_buf(),
            reason: "目标不是普通文件".to_owned(),
        });
    }
    Ok(meta.len())
}

/// 校验目标输出路径的基本合法性（必须有文件名与已存在的父目录，且不能指向目录或已有符号链接）。
pub fn validate_output_parent(output: &Path) -> Result<&Path, ToolboxError> {
    if output.file_name().is_none() {
        return Err(ToolboxError::InvalidPath {
            path: output.to_path_buf(),
            reason: "输出路径缺少文件名".to_owned(),
        });
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| ToolboxError::InvalidPath {
            path: output.to_path_buf(),
            reason: "输出路径缺少父目录".to_owned(),
        })?;
    let meta = fs::metadata(parent).map_err(|e| ToolboxError::io("检查输出目录", parent, e))?;
    if !meta.is_dir() {
        return Err(ToolboxError::InvalidPath {
            path: parent.to_path_buf(),
            reason: "输出父路径不是目录".to_owned(),
        });
    }
    Ok(parent)
}

/// 比较物理文件身份（跟随符号链接），不存在时返回 `Ok(None)`。
#[cfg(unix)]
fn file_identity(path: &Path) -> io::Result<Option<(u64, u64)>> {
    use std::os::unix::fs::MetadataExt;
    match fs::metadata(path) {
        Ok(meta) => Ok(Some((meta.dev(), meta.ino()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(windows)]
fn file_identity(path: &Path) -> io::Result<Option<same_file::Handle>> {
    match same_file::Handle::from_path(path) {
        Ok(handle) => Ok(Some(handle)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 确认候选输出路径与全部输入路径均不指向同一物理文件。
pub fn ensure_not_any_input(candidate: &Path, inputs: &[PathBuf]) -> Result<(), ToolboxError> {
    if let Some(cand_id) =
        file_identity(candidate).map_err(|e| ToolboxError::io("核对目标文件身份", candidate, e))?
    {
        for input in inputs {
            if file_identity(input).is_ok_and(|id| id.as_ref() == Some(&cand_id)) {
                return Err(ToolboxError::OutputIsInput {
                    path: candidate.to_path_buf(),
                });
            }
        }
    }
    // 即使目标尚不存在，也核对规范化父目录 + 文件名是否与任一输入路径重合（如尚未创建的同路径）
    if let (Some(parent), Some(name)) = (candidate.parent(), candidate.file_name())
        && let Ok(canon_parent) = fs::canonicalize(parent)
    {
        let cand_canon = canon_parent.join(name);
        for input in inputs {
            if let Ok(in_canon) = fs::canonicalize(input)
                && in_canon == cand_canon
            {
                return Err(ToolboxError::OutputIsInput {
                    path: candidate.to_path_buf(),
                });
            }
        }
    }
    Ok(())
}

/// 检查路径是否存在（不跟随符号链接，悬空符号链接也视为已占用）。
fn path_occupied(path: &Path) -> Result<bool, ToolboxError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(ToolboxError::io("检查目标路径", path, e)),
    }
}

/// 生成默认不重名的输出文件路径（如 `<原名>.<suffix>.<ext>`）。
pub fn default_output_path(input: &Path, suffix: &str, ext: &str) -> Result<PathBuf, ToolboxError> {
    let parent = input.parent().ok_or_else(|| ToolboxError::InvalidPath {
        path: input.to_path_buf(),
        reason: "输入路径缺少父目录".to_owned(),
    })?;
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("output");
    let file_name = if suffix.is_empty() {
        format!("{stem}.{ext}")
    } else {
        format!("{stem}.{suffix}.{ext}")
    };
    Ok(parent.join(file_name))
}

/// 按冲突策略解析最终输出路径：永不返回输入文件，也永不静默覆写已存在文件。
pub fn resolve_output_path(
    desired: &Path,
    inputs: &[PathBuf],
    policy: ConflictPolicy,
) -> Result<PathBuf, ToolboxError> {
    let parent = validate_output_parent(desired)?;
    ensure_not_any_input(desired, inputs)?;
    if !path_occupied(desired)? {
        return Ok(desired.to_path_buf());
    }
    match policy {
        ConflictPolicy::Fail => Err(ToolboxError::OutputExists {
            path: desired.to_path_buf(),
        }),
        ConflictPolicy::AutoNumber => {
            let stem = desired
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("output");
            let ext = desired.extension().and_then(|e| e.to_str());
            for n in 2..=MAX_AUTO_NUMBER {
                let candidate_name = match ext {
                    Some(ext) if !ext.is_empty() => format!("{stem} ({n}).{ext}"),
                    _ => format!("{stem} ({n})"),
                };
                let candidate = parent.join(candidate_name);
                match ensure_not_any_input(&candidate, inputs) {
                    Ok(()) => {}
                    Err(ToolboxError::OutputIsInput { .. }) => continue,
                    Err(err) => return Err(err),
                }
                if !path_occupied(&candidate)? {
                    return Ok(candidate);
                }
            }
            Err(ToolboxError::OutputExists {
                path: desired.to_path_buf(),
            })
        }
    }
}

/// 受控临时文件守卫：析构时若未显式 `commit` 发布，则自动删除临时文件。
pub struct TempOutput {
    path: PathBuf,
    committed: bool,
}

impl TempOutput {
    /// 在目标文件同目录下生成唯一的 `.solen-tmp-<随机十六进制>.<ext>` 临时文件并占位创建。
    pub fn create_near(target: &Path, ext: &str) -> Result<Self, ToolboxError> {
        let parent = validate_output_parent(target)?;
        for _ in 0..32 {
            let mut bytes = [0u8; 8];
            getrandom::fill(&mut bytes).map_err(|e| {
                ToolboxError::io(
                    "生成临时文件名",
                    parent,
                    io::Error::other(format!("随机数获取失败：{e}")),
                )
            })?;
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            let mut name = OsString::from(format!("{TEMP_PREFIX}{hex}"));
            if !ext.is_empty() {
                name.push(".");
                name.push(ext);
            }
            let candidate = parent.join(name);
            // 用 create_new(true) 原子抢占，避免碰撞或顺着同名符号链接写到他处
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(_) => {
                    return Ok(Self {
                        path: candidate,
                        committed: false,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(ToolboxError::io("创建临时文件", &candidate, e)),
            }
        }
        Err(ToolboxError::io(
            "创建临时文件",
            parent,
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "多次重试仍无法生成唯一临时文件",
            ),
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 刷新临时文件数据到持久存储。
    pub fn sync(&self) -> Result<(), ToolboxError> {
        File::options()
            .write(true)
            .open(&self.path)
            .and_then(|file| file.sync_all())
            .map_err(|e| ToolboxError::io("落盘同步临时文件", &self.path, e))
    }

    /// 原子无覆盖发布到目标路径（若并发期间目标路径已被占用，则按 `conflict` 重新选号或报错，绝不静默覆盖）。
    pub fn publish(
        mut self,
        desired: &Path,
        inputs: &[PathBuf],
        conflict: ConflictPolicy,
    ) -> Result<PathBuf, ToolboxError> {
        self.sync()?;
        let mut target = resolve_output_path(desired, inputs, conflict)?;
        for attempt in 0..16 {
            ensure_not_any_input(&target, inputs)?;
            match publish_no_overwrite(&self.path, &target) {
                Ok(()) => {
                    self.committed = true;
                    return Ok(target);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if conflict == ConflictPolicy::Fail || attempt == 15 {
                        return Err(ToolboxError::OutputExists { path: target });
                    }
                    target = resolve_output_path(desired, inputs, ConflictPolicy::AutoNumber)?;
                }
                Err(e) => return Err(ToolboxError::io("发布输出文件", &target, e)),
            }
        }
        Err(ToolboxError::OutputExists { path: target })
    }
}

impl Drop for TempOutput {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// 无覆盖原子发布：Unix 与 Windows（NTFS）均优先使用 `hard_link`（目标存在时由内核原子返回 `AlreadyExists`，
/// 杜绝 TOCTOU 竞态覆盖）再删除临时名；若底层文件系统不支持硬链接（如 FAT32/exFAT）则先以 `create_new(true)`
/// 独占校验并立即释放句柄，再 `rename`，失败时清理空占位文件。
fn publish_no_overwrite(temp: &Path, target: &Path) -> io::Result<()> {
    match fs::hard_link(temp, target) {
        Ok(()) => {
            let _ = fs::remove_file(temp);
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        Err(e) if e.kind() == io::ErrorKind::Unsupported || is_hardlink_unsupported(&e) => {
            let claimed = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(target)?;
            // 必须先关闭占位句柄，否则 Windows 下 rename 覆写打开中的目标会报共享冲突
            drop(claimed);
            if let Err(err) = fs::rename(temp, target) {
                let _ = fs::remove_file(target);
                return Err(err);
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn is_hardlink_unsupported(err: &io::Error) -> bool {
    match err.raw_os_error() {
        // Linux vfat/exfat 对 link(2) 返回 EPERM；回退路径仍由 create_new(true) 严格校验目标不存在与写权限
        #[cfg(unix)]
        Some(code) => code == libc::EOPNOTSUPP || code == libc::ENOSYS || code == libc::EPERM,
        #[cfg(windows)]
        Some(1 | 50) => true,
        _ => false,
    }
}

/// 计算文件的 SHA-256 十六进制摘要（用于测试与数据完整性核验）。
pub fn sha256_file(path: &Path) -> Result<String, ToolboxError> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut file = File::open(path).map_err(|e| ToolboxError::io("读取校验文件", path, e))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| ToolboxError::io("读取校验文件", path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let mut bytes = [0u8; 6];
        let _ = getrandom::fill(&mut bytes);
        let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("solen-toolbox-safety-{name}-{suffix}"));
        fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    #[test]
    fn refuses_overwriting_input_or_existing_output() {
        let dir = temp_dir("conflict");
        let input = dir.join("sample.mkv");
        fs::write(&input, b"original-bytes").expect("写入输入");

        // 严禁输出到原输入文件
        assert!(matches!(
            resolve_output_path(
                &input,
                std::slice::from_ref(&input),
                ConflictPolicy::AutoNumber
            ),
            Err(ToolboxError::OutputIsInput { .. })
        ));

        // 已存在的其他输出文件：Fail 拒绝，AutoNumber 自动编号
        let out = dir.join("sample.remux.mp4");
        fs::write(&out, b"other-file").expect("写入已有目标");
        assert!(matches!(
            resolve_output_path(&out, std::slice::from_ref(&input), ConflictPolicy::Fail),
            Err(ToolboxError::OutputExists { .. })
        ));
        let numbered = resolve_output_path(
            &out,
            std::slice::from_ref(&input),
            ConflictPolicy::AutoNumber,
        )
        .expect("自动编号应成功");
        assert_eq!(numbered, dir.join("sample.remux (2).mp4"));

        // 临时文件未发布时析构自动清理
        let tmp_path = {
            let tmp = TempOutput::create_near(&out, "mp4").expect("创建临时文件");
            assert!(tmp.path().exists());
            assert!(
                tmp.path()
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(TEMP_PREFIX))
            );
            tmp.path().to_path_buf()
        };
        assert!(!tmp_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn blocks_symlink_to_input_file() {
        use std::os::unix::fs::symlink;
        let dir = temp_dir("symlink");
        let input = dir.join("orig.mkv");
        let link = dir.join("alias.mkv");
        fs::write(&input, b"keep-me").expect("写输入");
        symlink(&input, &link).expect("建符号链接");

        assert!(matches!(
            resolve_output_path(
                &link,
                std::slice::from_ref(&input),
                ConflictPolicy::AutoNumber
            ),
            Err(ToolboxError::OutputIsInput { .. })
        ));
        let _ = fs::remove_dir_all(&dir);
    }
}
