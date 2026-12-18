//! 确认页只查询权限。编辑文件名时不试写，开始下载时由文件系统再次执行权限检查。

use std::io;
use std::path::Path;

use solen_app::OutputEntries;

/// 尚未创建的分类子目录只要求能在父目录中建目录。
pub(super) fn check(
    folder: &Path,
    category_subdir: bool,
    entries: OutputEntries,
) -> io::Result<&Path> {
    let (target, meta, entries) = match folder.metadata() {
        Err(e) if category_subdir && e.kind() == io::ErrorKind::NotFound => {
            // 分类目录本身若是失效的链接，不能再在同一位置建目录。
            match folder.symlink_metadata() {
                Ok(_) => return Err(e),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let parent = folder.parent().expect("自动分类子目录必有父目录");
            (parent, parent.metadata()?, OutputEntries::Directory)
        }
        result => (folder, result?, entries),
    };
    if !meta.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    check_access(target, entries)?;
    Ok(target)
}

#[cfg(windows)]
fn check_access(target: &Path, entries: OutputEntries) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt as _;

    // 文件夹的只读属性不能说明能否在其中新建文件。打开目录时由系统检查所需权限。
    const FILE_ADD_FILE: u32 = 0x0002;
    const FILE_ADD_SUBDIRECTORY: u32 = 0x0004;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let access = match entries {
        OutputEntries::File => FILE_ADD_FILE,
        OutputEntries::Directory => FILE_ADD_SUBDIRECTORY,
        OutputEntries::Both => FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY,
    };
    std::fs::OpenOptions::new()
        .access_mode(access)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(target)?;
    Ok(())
}

#[cfg(unix)]
fn check_access(target: &Path, _: OutputEntries) -> io::Result<()> {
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
        assert_eq!(check(&folder, true, OutputEntries::Both)?, root.path());
        assert_eq!(
            check(&folder, false, OutputEntries::File)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        fs::write(&folder, b"keep")?;
        assert_eq!(
            check(&folder, true, OutputEntries::Directory)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotADirectory
        );
        assert_eq!(fs::read(&folder)?, b"keep");
        root.close()
    }

    #[cfg(unix)]
    #[test]
    fn automatic_subfolder_follows_only_valid_links() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let link = root.path().join("Videos");
        let target = root.path().join("external");
        std::os::unix::fs::symlink(&target, &link)?;
        assert_eq!(
            check(&link, true, OutputEntries::Both).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        fs::create_dir(&target)?;
        assert_eq!(check(&link, true, OutputEntries::Both)?, link);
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
        assert_eq!(check(&folder, false, OutputEntries::Both)?, folder);
        assert_eq!(fs::read_dir(&folder)?.count(), 0);
        fs::create_dir(folder.join("work"))?;
        fs::write(folder.join("index.m3u8"), b"#EXTM3U")?;
        root.close()
    }
}
