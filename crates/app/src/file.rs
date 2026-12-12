use std::fs::{File, OpenOptions};
use std::path::Path;

/// 不跟随符号链接，打开 FIFO 时不等待写入者。读取前须用句柄的元数据确认是普通文件。
pub(crate) fn open_no_follow(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // O_NOFOLLOW 拒绝打开符号链接；O_NONBLOCK 防止打开命名管道时阻塞线程。
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_FLAG_OPEN_REPARSE_POINT：打开重解析点本身而不跟随目标，后续 `file.metadata().file_type().is_file()` 会将其拒掉。
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    opts.open(path)
}
