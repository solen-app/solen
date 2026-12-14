//! 同句柄防 TOCTOU 普通文件核验。
//!
//! 宿主接管不可信插件子进程写出的产物时（先移入不在子进程沙盒白名单内的私有 `verified/` 目录，再调用
//! [`open_verified_regular_file`]）：
//! 1. 打开阶段禁止跟随符号链接 / Windows 重解析点，并在类 Unix 系统上附带 `O_NONBLOCK` 防止恶意具名管道（FIFO）阻塞 `open`；
//! 2. 在**已打开的同一文件句柄**上读取元数据并核验：必须是普通文件、硬链接计数 `nlink == 1`（防止子进程在沙盒可写目录内保留
//!    同 inode 硬链接继续并发篡改内容），随后清除 `O_NONBLOCK` 并返回句柄与确切字节长度。

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// 文件未通过独占普通文件句柄核验的具体原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifiedFileProblem {
    /// 目标是符号链接、重解析点，或打开被 `O_NOFOLLOW` 拦截。
    SymlinkOrReparsePoint,
    /// 目标不是普通文件（例如目录、FIFO、套接字、设备节点）。
    NotRegularFile,
    /// 目标硬链接数不为 1（子进程可能持有指向同一 inode 的另一硬链接）。
    HardLinked { nlink: u64 },
}

impl fmt::Display for VerifiedFileProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VerifiedFileProblem::SymlinkOrReparsePoint => {
                f.write_str("目标路径是符号链接或重解析点")
            }
            VerifiedFileProblem::NotRegularFile => f.write_str("目标路径不是普通文件"),
            VerifiedFileProblem::HardLinked { nlink } => {
                write!(f, "目标文件存在额外硬链接（nlink = {nlink}，要求为 1）")
            }
        }
    }
}

impl std::error::Error for VerifiedFileProblem {}

/// 以不跟随符号链接的方式只读打开 `path`，并在同一文件句柄上核验其为 `nlink == 1` 的独占普通文件，返回打开的句柄与字节数。
pub fn open_verified_regular_file(path: &Path) -> io::Result<(File, u64)> {
    open_platform(path)
}

#[cfg(unix)]
fn open_platform(path: &Path) -> io::Result<(File, u64)> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                VerifiedFileProblem::SymlinkOrReparsePoint,
            ));
        }
        // FreeBSD / 部分实现针对 O_NOFOLLOW 命中符号链接可能返回 EMLINK 或 EFTYPE
        Err(err) if err.raw_os_error() == Some(libc::EMLINK) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                VerifiedFileProblem::SymlinkOrReparsePoint,
            ));
        }
        Err(err) => return Err(err),
    };

    // File::metadata 在 Unix 上对底层 fd 调用 fstat，全程基于同一句柄，无路径二次解析。
    let meta = file.metadata()?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            VerifiedFileProblem::SymlinkOrReparsePoint,
        ));
    }
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            VerifiedFileProblem::NotRegularFile,
        ));
    }
    let nlink = meta.nlink();
    if nlink != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            VerifiedFileProblem::HardLinked { nlink },
        ));
    }

    let fd = file.as_raw_fd();
    // SAFETY: `fd` 来自存活的 `File` 句柄，`F_GETFL` 不修改状态且无需额外指针参数。
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags >= 0 && (flags & libc::O_NONBLOCK) != 0 {
        // SAFETY: `fd` 为刚通过普通文件核验的有效描述符，仅清除 `O_NONBLOCK` 标志位。
        let _cleared = unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
    }

    Ok((file, meta.len()))
}

#[cfg(windows)]
fn open_platform(path: &Path) -> io::Result<(File, u64)> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const FILE_ATTRIBUTE_DEVICE: u32 = 0x0000_0040;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const FILE_TYPE_DISK: u32 = 0x0001;

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low_date_time: u32,
        high_date_time: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    unsafe extern "system" {
        fn GetFileInformationByHandle(
            file: *mut core::ffi::c_void,
            file_information: *mut ByHandleFileInformation,
        ) -> i32;
        fn GetFileType(file: *mut core::ffi::c_void) -> u32;
    }

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;

    let raw = file.as_raw_handle();
    // SAFETY: `raw` 来自存活的 `File` 句柄，`GetFileType` 只读查询句柄类别。
    let file_type = unsafe { GetFileType(raw) };
    if file_type != FILE_TYPE_DISK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            VerifiedFileProblem::NotRegularFile,
        ));
    }

    let mut info = ByHandleFileInformation::default();
    // SAFETY: `raw` 为有效磁盘文件句柄，`&mut info` 为独占对齐的 `BY_HANDLE_FILE_INFORMATION` 缓冲区。
    let ok = unsafe { GetFileInformationByHandle(raw, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if (info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            VerifiedFileProblem::SymlinkOrReparsePoint,
        ));
    }
    if (info.file_attributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_DEVICE)) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            VerifiedFileProblem::NotRegularFile,
        ));
    }
    let nlink = u64::from(info.number_of_links);
    if nlink != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            VerifiedFileProblem::HardLinked { nlink },
        ));
    }
    let size = (u64::from(info.file_size_high) << 32) | u64::from(info.file_size_low);
    Ok((file, size))
}

#[cfg(not(any(unix, windows)))]
fn open_platform(path: &Path) -> io::Result<(File, u64)> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            VerifiedFileProblem::SymlinkOrReparsePoint,
        ));
    }
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            VerifiedFileProblem::NotRegularFile,
        ));
    }
    let file = OpenOptions::new().read(true).open(path)?;
    let fmeta = file.metadata()?;
    if !fmeta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            VerifiedFileProblem::NotRegularFile,
        ));
    }
    Ok((file, fmeta.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "solen-sandbox-verify-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn accepts_exclusive_regular_file_and_reads_exact_bytes() {
        let dir = temp_dir("ok");
        let file_path = dir.join("payload.bin");
        std::fs::write(&file_path, b"hello-verified").unwrap();

        let (mut file, size) = open_verified_regular_file(&file_path).unwrap();
        assert_eq!(size, 14);
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"hello-verified");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_hard_linked_file() {
        let dir = temp_dir("hardlink");
        let original = dir.join("a.bin");
        let twin = dir.join("b.bin");
        std::fs::write(&original, b"shared-inode").unwrap();
        std::fs::hard_link(&original, &twin).unwrap();

        let err = open_verified_regular_file(&original).unwrap_err();
        let problem = err
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<VerifiedFileProblem>());
        assert_eq!(problem, Some(&VerifiedFileProblem::HardLinked { nlink: 2 }));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_directory() {
        let dir = temp_dir("dir");
        let sub = dir.join("subdir");
        std::fs::create_dir_all(&sub).unwrap();

        let err = open_verified_regular_file(&sub).unwrap_err();
        let problem = err
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<VerifiedFileProblem>());
        assert_eq!(problem, Some(&VerifiedFileProblem::NotRegularFile));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_and_fifo_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;

        let dir = temp_dir("symlink-fifo");
        let target = dir.join("real.bin");
        std::fs::write(&target, b"secret").unwrap();
        let link = dir.join("link.bin");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = open_verified_regular_file(&link).unwrap_err();
        let problem = err
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<VerifiedFileProblem>());
        assert_eq!(problem, Some(&VerifiedFileProblem::SymlinkOrReparsePoint));

        let fifo = dir.join("pipe.bin");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo` 是以 NUL 结尾的有效路径字符串，在测试私有临时目录内创建 0600 具名管道。
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0);

        let err = open_verified_regular_file(&fifo).unwrap_err();
        let problem = err
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<VerifiedFileProblem>());
        assert_eq!(problem, Some(&VerifiedFileProblem::NotRegularFile));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
