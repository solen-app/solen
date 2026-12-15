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
use std::path::{Path, PathBuf};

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

/// 核验已存在的目录 `dir` 自身绝非符号链接或 Windows 重解析点（如 NTFS Junction `IO_REPARSE_TAG_MOUNT_POINT`），
/// 并在同一已验证句柄上解析返回其最终规范路径（替代会盲目跟随 Junction 的 `std::fs::canonicalize`）。
pub fn canonicalize_existing_dir_no_reparse(dir: &Path) -> io::Result<PathBuf> {
    canonicalize_dir_platform(dir)
}

/// 核验 `target` 在词法绝对路径上严格位于 `base` 之下（或等于 `base`），且从 `base` 到 `target` 之间所有已存在的路径分量均非符号链接或重解析点。
pub fn verify_no_reparse_under(base: &Path, target: &Path) -> io::Result<()> {
    let abs_base = std::path::absolute(base)?;
    let abs_target = std::path::absolute(target)?;
    let Ok(rel) = abs_target.strip_prefix(&abs_base) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "路径 {} 不在受控基准目录 {} 之下",
                abs_target.display(),
                abs_base.display()
            ),
        ));
    };

    if check_entry_exists_no_follow(&abs_base)? {
        let is_dir = check_existing_not_reparse(&abs_base)?;
        if !is_dir {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                VerifiedFileProblem::NotRegularFile,
            ));
        }
    } else {
        return Ok(());
    }

    let mut cur = abs_base;
    for comp in rel.components() {
        cur.push(comp.as_os_str());
        if !check_entry_exists_no_follow(&cur)? {
            break;
        }
        let _is_dir = check_existing_not_reparse(&cur)?;
    }
    Ok(())
}

/// 以绝不跟随符号链接与 Windows 重解析点的方式深度遍历已存在目录 `dir` 子树，确认根及所有后代条目均不含符号链接或重解析点。
pub fn verify_dir_tree_no_reparse(dir: &Path) -> io::Result<()> {
    let is_dir = check_existing_not_reparse(dir)?;
    if !is_dir {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "目标路径不是普通目录",
        ));
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current)? {
            let entry = entry?;
            let entry_path = entry.path();
            let child_is_dir = check_existing_not_reparse(&entry_path)?;
            if child_is_dir {
                stack.push(entry_path);
            }
        }
    }
    Ok(())
}

/// 在一组受控基准根 `roots` 下安全创建（或复用）目录 `target`：
/// 若 `target` 落在某个 `root` 之下，在创建前后逐分量核验无符号链接或重解析点，并校验最终规范路径仍位于 `root` 规范路径之下；
/// 若不在 `roots` 之下，仍核验 `target` 自身绝非符号链接或重解析点。返回 `target` 的词法绝对路径。
pub fn ensure_verified_dir(roots: &[&Path], target: &Path) -> io::Result<PathBuf> {
    let abs_target = std::path::absolute(target)?;
    let mut matched_root: Option<PathBuf> = None;
    for &root in roots {
        let abs_root = std::path::absolute(root)?;
        if abs_target.starts_with(&abs_root) {
            verify_no_reparse_under(&abs_root, &abs_target)?;
            matched_root = Some(abs_root);
            break;
        }
    }
    if matched_root.is_none() && check_entry_exists_no_follow(&abs_target)? {
        let is_dir = check_existing_not_reparse(&abs_target)?;
        if !is_dir {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "目标路径不是普通目录",
            ));
        }
    }

    std::fs::create_dir_all(&abs_target)?;

    if let Some(ref abs_root) = matched_root {
        verify_no_reparse_under(abs_root, &abs_target)?;
        let canon_root = canonicalize_existing_dir_no_reparse(abs_root)?;
        let canon_target = canonicalize_existing_dir_no_reparse(&abs_target)?;
        if !canon_target.starts_with(&canon_root) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                VerifiedFileProblem::SymlinkOrReparsePoint,
            ));
        }
    } else {
        let _ = canonicalize_existing_dir_no_reparse(&abs_target)?;
    }
    Ok(abs_target)
}

fn check_entry_exists_no_follow(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn check_existing_not_reparse(path: &Path) -> io::Result<bool> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            VerifiedFileProblem::SymlinkOrReparsePoint,
        ));
    }
    Ok(meta.is_dir())
}

#[cfg(unix)]
fn canonicalize_dir_platform(dir: &Path) -> io::Result<PathBuf> {
    let is_dir = check_existing_not_reparse(dir)?;
    if !is_dir {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "目标路径不是普通目录",
        ));
    }
    std::fs::canonicalize(dir)
}

#[cfg(not(any(unix, windows)))]
fn check_existing_not_reparse(path: &Path) -> io::Result<bool> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            VerifiedFileProblem::SymlinkOrReparsePoint,
        ));
    }
    Ok(meta.is_dir())
}

#[cfg(not(any(unix, windows)))]
fn canonicalize_dir_platform(dir: &Path) -> io::Result<PathBuf> {
    let is_dir = check_existing_not_reparse(dir)?;
    if !is_dir {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "目标路径不是普通目录",
        ));
    }
    std::fs::canonicalize(dir)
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

#[cfg(windows)]
fn check_existing_not_reparse(path: &Path) -> io::Result<bool> {
    let (_file, is_dir) = open_win_entry_no_reparse(path)?;
    Ok(is_dir)
}

#[cfg(windows)]
fn canonicalize_dir_platform(dir: &Path) -> io::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;
    use std::os::windows::io::AsRawHandle as _;

    const VOLUME_NAME_DOS: u32 = 0x0000_0000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFinalPathNameByHandleW(
            file: *mut core::ffi::c_void,
            file_path: *mut u16,
            cch_file_path: u32,
            flags: u32,
        ) -> u32;
    }

    let (file, is_dir) = open_win_entry_no_reparse(dir)?;
    if !is_dir {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "目标路径不是普通目录",
        ));
    }
    let raw = file.as_raw_handle();
    let mut buf = vec![0u16; 512];
    let cap = buf.len() as u32;
    // SAFETY: `raw` 为已核验无重解析点的存活目录句柄，`buf` 为独占可写缓冲区。
    let mut len = unsafe { GetFinalPathNameByHandleW(raw, buf.as_mut_ptr(), cap, VOLUME_NAME_DOS) };
    if len >= buf.len() as u32 {
        buf.resize(len as usize + 1, 0);
        let cap2 = buf.len() as u32;
        // SAFETY: `buf` 已扩容至 `len + 1` 个 UTF-16 单元。
        len = unsafe { GetFinalPathNameByHandleW(raw, buf.as_mut_ptr(), cap2, VOLUME_NAME_DOS) };
    }
    if len == 0 || (len as usize) >= buf.len() {
        return Err(io::Error::last_os_error());
    }
    Ok(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
}

#[cfg(windows)]
fn open_win_entry_no_reparse(path: &Path) -> io::Result<(File, bool)> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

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
    }

    // 使用 `access_mode(0)` 仅请求元数据访问，配合 `FILE_FLAG_OPEN_REPARSE_POINT` 既绝不跟随 NTFS Junction / 符号链接，又不会与排他文件锁冲突。
    let file = OpenOptions::new()
        .read(true)
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let raw = file.as_raw_handle();
    let mut info = ByHandleFileInformation::default();
    // SAFETY: `raw` 为存活句柄，`&mut info` 为独占对齐的 `BY_HANDLE_FILE_INFORMATION` 缓冲区。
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
    Ok((file, (info.file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0))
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

    #[cfg(windows)]
    #[test]
    fn rejects_reparse_point_without_following() {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt as _;
        use std::os::windows::fs::OpenOptionsExt as _;
        use std::os::windows::io::AsRawHandle as _;
        use std::ptr;

        const FILE_SHARE_READ_WRITE_DEL: u32 = 0x0000_0007;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
        const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn DeviceIoControl(
                device: *mut core::ffi::c_void,
                io_control_code: u32,
                in_buffer: *const core::ffi::c_void,
                in_buffer_size: u32,
                out_buffer: *mut core::ffi::c_void,
                out_buffer_size: u32,
                bytes_returned: *mut u32,
                overlapped: *mut core::ffi::c_void,
            ) -> i32;
        }

        let dir = temp_dir("win-reparse");
        let victim = dir.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("secret.bin"), b"SECRET").unwrap();

        // 在任意普通非管理员 Windows 上用无特权 IO_REPARSE_TAG_MOUNT_POINT 构造真实 NTFS 重解析点，
        // 核验 open_verified_regular_file / canonicalize_existing_dir_no_reparse / verify_no_reparse_under 均准确识别并拒绝。
        let junction = dir.join("junc");
        std::fs::create_dir_all(&junction).unwrap();
        let abs_victim = std::fs::canonicalize(&victim).unwrap();
        let victim_str = abs_victim.to_string_lossy();
        let clean_victim = victim_str.strip_prefix(r"\\?\").unwrap_or(&victim_str);
        let subst_str = format!(r"\??\{clean_victim}");
        let mut subst_u16: Vec<u16> = OsStr::new(&subst_str).encode_wide().collect();
        subst_u16.push(0);
        let mut print_u16: Vec<u16> = OsStr::new(clean_victim).encode_wide().collect();
        print_u16.push(0);

        let subst_bytes = (subst_u16.len() - 1) * 2;
        let print_bytes = (print_u16.len() - 1) * 2;
        let path_buf_len = subst_u16.len() * 2 + print_u16.len() * 2;
        let data_len = 8 + path_buf_len;
        let mut rdb: Vec<u8> = Vec::with_capacity(8 + data_len);
        rdb.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        rdb.extend_from_slice(&(data_len as u16).to_le_bytes());
        rdb.extend_from_slice(&0u16.to_le_bytes());
        rdb.extend_from_slice(&0u16.to_le_bytes());
        rdb.extend_from_slice(&(subst_bytes as u16).to_le_bytes());
        rdb.extend_from_slice(&((subst_bytes + 2) as u16).to_le_bytes());
        rdb.extend_from_slice(&(print_bytes as u16).to_le_bytes());
        for u in &subst_u16 {
            rdb.extend_from_slice(&u.to_le_bytes());
        }
        for u in &print_u16 {
            rdb.extend_from_slice(&u.to_le_bytes());
        }

        let handle_file = OpenOptions::new()
            .write(true)
            .share_mode(FILE_SHARE_READ_WRITE_DEL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&junction)
            .unwrap();
        let mut returned: u32 = 0;
        let raw_h = handle_file.as_raw_handle();
        // SAFETY: `raw_h` 为独占刚打开的测试重解析点目录句柄，`rdb` 构造完整合法的 `REPARSE_DATA_BUFFER`。
        let ok = unsafe {
            DeviceIoControl(
                raw_h,
                FSCTL_SET_REPARSE_POINT,
                rdb.as_ptr().cast(),
                rdb.len() as u32,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            )
        };
        assert_ne!(
            ok,
            0,
            "设置测试 NTFS Junction 失败：{}",
            io::Error::last_os_error()
        );
        drop(handle_file);

        let err = open_verified_regular_file(&junction).unwrap_err();
        let problem = err
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<VerifiedFileProblem>());
        assert_eq!(problem, Some(&VerifiedFileProblem::SymlinkOrReparsePoint));
        assert!(canonicalize_existing_dir_no_reparse(&junction).is_err());
        assert!(verify_no_reparse_under(&dir, &junction.join("secret.bin")).is_err());
        assert!(verify_dir_tree_no_reparse(&dir).is_err());

        let _ = std::fs::remove_dir(&junction);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
