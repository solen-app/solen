//! 确认页只查询权限。编辑文件名时不试写，开始下载时由文件系统再次执行权限检查。

use std::io;
use std::path::Path;

#[derive(Clone, Copy)]
pub(super) enum Create {
    File,
    Directory,
    Both,
}

/// 尚未创建的分类子目录只要求能在父目录中建目录。
pub(super) fn check(folder: &Path, category_subdir: bool, create: Create) -> io::Result<&Path> {
    let (target, meta, create) = match folder.metadata() {
        Err(e) if category_subdir && e.kind() == io::ErrorKind::NotFound => {
            let parent = folder.parent().expect("自动分类子目录必有父目录");
            (parent, parent.metadata()?, Create::Directory)
        }
        result => (folder, result?, create),
    };
    if !meta.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    check_access(target, create)?;
    Ok(target)
}

#[cfg(windows)]
fn check_access(target: &Path, create: Create) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt as _;

    // 文件夹的只读属性不能说明能否在其中新建文件。打开目录时由系统检查所需权限。
    const FILE_ADD_FILE: u32 = 0x0002;
    const FILE_ADD_SUBDIRECTORY: u32 = 0x0004;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let access = match create {
        Create::File => FILE_ADD_FILE,
        Create::Directory => FILE_ADD_SUBDIRECTORY,
        Create::Both => FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY,
    };
    std::fs::OpenOptions::new()
        .access_mode(access)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(target)?;
    Ok(())
}

#[cfg(unix)]
fn check_access(target: &Path, _: Create) -> io::Result<()> {
    use rustix::fs::{Access, access};

    access(target, Access::WRITE_OK | Access::EXEC_OK)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_an_automatic_subfolder_may_be_missing() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let folder = root.path().join("Videos");
        assert_eq!(check(&folder, true, Create::Both)?, root.path());
        assert_eq!(
            check(&folder, false, Create::File).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        fs::write(&folder, b"keep")?;
        assert_eq!(
            check(&folder, true, Create::Directory).unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );
        assert_eq!(fs::read(&folder)?, b"keep");
        root.close()
    }

    #[cfg(windows)]
    #[test]
    fn readonly_attribute_allows_downloads_in_a_writable_folder() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let folder = root.path().join("Videos");
        fs::create_dir(&folder)?;
        let mut permissions = folder.metadata()?.permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&folder, permissions)?;
        assert!(folder.metadata()?.permissions().readonly());
        assert_eq!(check(&folder, false, Create::Both)?, folder);
        assert_eq!(fs::read_dir(&folder)?.count(), 0);
        fs::create_dir(folder.join("work"))?;
        fs::write(folder.join("index.m3u8"), b"#EXTM3U")?;
        root.close()
    }
}
