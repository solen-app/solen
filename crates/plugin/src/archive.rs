//! 文件的核对与解包（阻塞的文件读写，调用方放在阻塞线程上）：SHA-256、随应用带的 Python（tar 经 zstd 压缩）、插件包
//! （zip）与本地目录的复制。解包与复制只放普通文件与目录：绝对路径、`..`、链接与别的特殊文件一律拒绝。

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::manifest::validate_rel_path;

/// 插件包解开后最多多少字节：正常插件包仅含脚本、清单与锁定文件（通常不足数 MB），超过即当作坏包，挡住压缩炸弹。
pub(crate) const UNPACKED_LIMIT: u64 = 256 << 20;
/// 插件包最多多少个条目，理由同上。
pub(crate) const ENTRY_LIMIT: usize = 20_000;

/// 解包或复制失败。
#[derive(Debug, thiserror::Error)]
pub(crate) enum UnpackError {
    /// 包的内容不对：认不出、越界的路径、链接、过大
    #[error("{0}")]
    Content(String),
    /// 本机读写失败：说明里有系统给的原因
    #[error("{0}")]
    Disk(String),
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 文件 `path` 的 SHA-256，小写十六进制。
pub(crate) fn sha256_of(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

/// `name`（包里以 `/` 分隔的相对路径）在 `into` 下的位置；绝对路径、带盘符或冒号、反斜杠、`..`、`.`、空段或控制字符
/// 时为 None（各平台同一套规则，不依赖宿主系统的路径解析）。
fn inside(into: &Path, name: &str) -> Option<PathBuf> {
    if name.contains(':') || validate_rel_path(name, "archive").is_err() {
        return None;
    }
    Some(
        name.split('/')
            .fold(into.to_path_buf(), |acc, part| acc.join(part)),
    )
}

/// 把 tar 经 zstd 压缩的 `bytes`（随应用带的 Python）解进 `into`（已存在的空目录），保留可执行权限。条目越出 `into`
/// 时报 [`UnpackError::Content`]，解了一半的留在 `into` 里由调用方删。
pub(crate) fn unpack_tar_zst(bytes: &[u8], into: &Path) -> Result<(), UnpackError> {
    let content = |error: &dyn std::fmt::Display| UnpackError::Content(error.to_string());
    // 写文件出错（磁盘满、没有权限、被杀毒软件拦下）是本机的事，链里有系统的错误码；别的是包的内容不对
    let failed = |error: std::io::Error| {
        let (described, os) = chain(&error);
        if os {
            UnpackError::Disk(format!("{}：{described}", into.display()))
        } else {
            UnpackError::Content(described)
        }
    };
    let decoder =
        ruzstd::decoding::StreamingDecoder::new(bytes).map_err(|error| content(&error))?;
    let mut tar = tar::Archive::new(decoder);
    tar.set_preserve_permissions(true);
    for entry in tar.entries().map_err(failed)? {
        let mut entry = entry.map_err(failed)?;
        // unpack_in 拒绝越出 `into` 的条目时返回 false
        if !entry.unpack_in(into).map_err(failed)? {
            let name = entry.path().map_err(|error| content(&error))?.into_owned();
            return Err(UnpackError::Content(format!(
                "条目 {} 越出了解包目录",
                name.display()
            )));
        }
    }
    Ok(())
}

/// 把 zip 文件 `archive` 解进 `into`（已存在的空目录）。只收普通文件与目录；条目的路径越出 `into`、是链接或别的特殊
/// 文件、解开后超过 [`UNPACKED_LIMIT`] 或条目多于 [`ENTRY_LIMIT`] 时报 [`UnpackError::Content`]。解了一半的留在
/// `into` 里由调用方删。文件权限不照包里的：插件包里没有可执行文件。
pub(crate) fn unpack_zip(archive: &Path, into: &Path) -> Result<(), UnpackError> {
    let disk = |path: &Path, error: &dyn std::fmt::Display| {
        UnpackError::Disk(format!("{}：{error}", path.display()))
    };
    let file = File::open(archive).map_err(|error| disk(archive, &error))?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|error| UnpackError::Content(format!("不是有效的 zip 文件：{error}")))?;
    if zip.len() > ENTRY_LIMIT {
        return Err(UnpackError::Content(format!("条目多于 {ENTRY_LIMIT} 个")));
    }
    let mut written: u64 = 0;
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|error| UnpackError::Content(format!("第 {index} 个条目读不出：{error}")))?;
        let name = entry
            .name()
            .map_err(|error| {
                UnpackError::Content(format!("第 {index} 个条目的名字读不出：{error}"))
            })?
            .into_owned();
        let is_dir_name = name.ends_with('/');
        let trimmed = name.trim_end_matches('/');
        let target = inside(into, trimmed)
            .ok_or_else(|| UnpackError::Content(format!("条目 {name:?} 越出了解包目录")))?;
        if entry.is_symlink() {
            return Err(UnpackError::Content(format!("条目 {name:?} 是链接")));
        }
        if let Some(mode) = entry.unix_mode() {
            let file_type = mode & 0o170000;
            if file_type != 0 && file_type != 0o100000 && file_type != 0o040000 {
                return Err(UnpackError::Content(format!("条目 {name:?} 是特殊文件")));
            }
            if file_type == 0o040000 && !is_dir_name && !entry.is_dir() {
                return Err(UnpackError::Content(format!(
                    "条目 {name:?} 的目录标志不一致"
                )));
            }
        }
        if is_dir_name || entry.is_dir() {
            if target.is_file() {
                return Err(UnpackError::Content(format!(
                    "条目 {name:?} 与已有文件重名"
                )));
            }
            std::fs::create_dir_all(&target).map_err(|error| disk(&target, &error))?;
            continue;
        }
        if !entry.is_file() {
            return Err(UnpackError::Content(format!("条目 {name:?} 不是普通文件")));
        }
        if let Some(parent) = target.parent() {
            if parent.is_file() {
                return Err(UnpackError::Content(format!(
                    "条目 {name:?} 的父路径是普通文件"
                )));
            }
            std::fs::create_dir_all(parent).map_err(|error| disk(parent, &error))?;
        }
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    UnpackError::Content(format!("条目 {name:?} 重复或与目录重名"))
                } else {
                    disk(&target, &error)
                }
            })?;
        let left = UNPACKED_LIMIT - written;
        // 多读一个字节看是不是超了：条目头里写的大小不可信；解压读错与目标写盘错分开归类（flate2 对损坏/截断的
        // Deflate 流报 InvalidInput / UnexpectedEof，只有底层携带系统错误码才算磁盘故障）
        let mut limited = (&mut entry).take(left + 1);
        let mut copied: u64 = 0;
        let mut buf = [0u8; 64 << 10];
        loop {
            let read = limited.read(&mut buf).map_err(|error| {
                let (described, os) = chain(&error);
                if os {
                    UnpackError::Disk(format!("{}：{described}", archive.display()))
                } else {
                    UnpackError::Content(format!("条目 {name:?} 解不开：{described}"))
                }
            })?;
            if read == 0 {
                break;
            }
            copied += read as u64;
            if copied > left {
                return Err(UnpackError::Content(format!(
                    "解开后超过 {} MiB",
                    UNPACKED_LIMIT >> 20
                )));
            }
            out.write_all(&buf[..read])
                .map_err(|error| disk(&target, &error))?;
        }
        written += copied;
    }
    Ok(())
}

/// 把目录 `from` 里的普通文件与目录复制进 `into`（不存在，复制时建）。遇到链接或别的特殊文件、总量超过
/// [`UNPACKED_LIMIT`] 或文件多于 [`ENTRY_LIMIT`] 时报 [`UnpackError::Content`]；跳过以 `.` 开头的条目（版本库目录等）
/// 与 `__pycache__`。复制了一半的留在 `into` 里由调用方删。
pub(crate) fn copy_dir(from: &Path, into: &Path) -> Result<(), UnpackError> {
    let disk = |path: &Path, error: &dyn std::fmt::Display| {
        UnpackError::Disk(format!("{}：{error}", path.display()))
    };
    let mut total: u64 = 0;
    let mut entries: usize = 0;
    let mut pending = vec![(from.to_path_buf(), into.to_path_buf())];
    while let Some((source, target)) = pending.pop() {
        std::fs::create_dir(&target).map_err(|error| disk(&target, &error))?;
        for entry in std::fs::read_dir(&source).map_err(|error| disk(&source, &error))? {
            let entry = entry.map_err(|error| disk(&source, &error))?;
            let name = entry.file_name();
            let text = name.to_string_lossy();
            if text.starts_with('.') || text == "__pycache__" {
                continue;
            }
            entries += 1;
            if entries > ENTRY_LIMIT {
                return Err(UnpackError::Content(format!("文件多于 {ENTRY_LIMIT} 个")));
            }
            let path = entry.path();
            let kind = entry.file_type().map_err(|error| disk(&path, &error))?;
            if kind.is_dir() {
                pending.push((path, target.join(&name)));
            } else if kind.is_file() {
                total += entry.metadata().map_err(|error| disk(&path, &error))?.len();
                if total > UNPACKED_LIMIT {
                    return Err(UnpackError::Content(format!(
                        "目录超过 {} MiB",
                        UNPACKED_LIMIT >> 20
                    )));
                }
                let copied = target.join(&name);
                std::fs::copy(&path, &copied).map_err(|error| disk(&path, &error))?;
            } else {
                return Err(UnpackError::Content(format!(
                    "{} 是链接或特殊文件",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

/// `error` 连同它包着的各层错误的说明（以「：」接起来），与其中有没有一层是带系统错误码的 `io::Error`。tar 把写文件的
/// 错误包成自己的错误再包进 `io::Error`：最外层没有错误码，说明里也没有系统的原因。
fn chain(error: &std::io::Error) -> (String, bool) {
    let mut described = error.to_string();
    let mut os = error.raw_os_error().is_some();
    // io::Error 的 source() 跳过它包着的那一层（直接给那一层的 source），所以先取 get_ref
    let mut next: Option<&(dyn std::error::Error + 'static)> = error
        .get_ref()
        .map(|inner| inner as &(dyn std::error::Error + 'static));
    while let Some(inner) = next {
        let text = inner.to_string();
        if !described.ends_with(&text) {
            described = format!("{described}：{text}");
        }
        let io = inner.downcast_ref::<std::io::Error>();
        os |= io.is_some_and(|io| io.raw_os_error().is_some());
        next = match io {
            Some(io) => io
                .get_ref()
                .map(|inner| inner as &(dyn std::error::Error + 'static)),
            None => inner.source(),
        };
    }
    (described, os)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "solen-plugin-archive-{name}-{}",
            std::process::id()
        ));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sha256_matches_the_known_digest() {
        let dir = dir("sha");
        let path = dir.join("abc");
        std::fs::write(&path, b"abc").unwrap();
        let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(sha256_of(&path).unwrap(), expected);
    }

    /// 一个条目 `name`（内容 `ok`、权限 0o755）的 tar 经 zstd 压缩。
    fn tar_zst(name: &str) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(2);
        header.set_mode(0o755);
        // set_path 拒绝 `..`，越界的名字直接写进头里
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_cksum();
        tar.append(&header, &b"ok"[..]).unwrap();
        let tar = tar.into_inner().unwrap();
        ruzstd::encoding::compress_to_vec(
            tar.as_slice(),
            ruzstd::encoding::CompressionLevel::Fastest,
        )
    }

    #[test]
    fn tar_zst_entries_unpack_with_their_mode_and_escapes_are_refused() {
        let dir = dir("tar");
        let into = dir.join("out");
        std::fs::create_dir(&into).unwrap();
        unpack_tar_zst(&tar_zst("python/bin/python3"), &into).unwrap();
        assert_eq!(
            std::fs::read(into.join("python/bin/python3")).unwrap(),
            b"ok"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(into.join("python/bin/python3"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        let into = dir.join("evil-out");
        std::fs::create_dir(&into).unwrap();
        assert!(matches!(
            unpack_tar_zst(&tar_zst("../escaped"), &into),
            Err(UnpackError::Content(_))
        ));
        assert!(!dir.join("escaped").exists());
        assert!(matches!(
            unpack_tar_zst(b"not zstd", &into),
            Err(UnpackError::Content(_))
        ));
    }

    /// 写不进去（这里是只读目录）是本机的事：报磁盘，说明里有系统给的原因。
    #[cfg(unix)]
    #[test]
    fn a_write_that_the_system_refuses_is_a_disk_error_with_its_reason() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = dir("readonly");
        let into = dir.join("out");
        std::fs::create_dir(&into).unwrap();
        std::fs::set_permissions(&into, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = unpack_tar_zst(&tar_zst("python/bin/python3"), &into);
        std::fs::set_permissions(&into, std::fs::Permissions::from_mode(0o755)).unwrap();
        match result {
            Err(UnpackError::Disk(message)) => assert!(
                message.contains(&std::io::Error::from_raw_os_error(13).to_string()),
                "{message}"
            ),
            other => panic!("{other:?}"),
        }
    }

    /// 只有普通文件的 zip 照解；越界的路径、链接都拒绝，什么也不写到解包目录外。
    #[test]
    fn zip_entries_unpack_and_escapes_and_links_are_refused() {
        let dir = dir("zip");
        let write = |name: &str, entries: &[(&str, Option<&str>)]| {
            let path = dir.join(name);
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (entry, link) in entries {
                match link {
                    Some(target) => zip.add_symlink(*entry, *target, options).unwrap(),
                    None => {
                        zip.start_file(*entry, options).unwrap();
                        zip.write_all(b"print(1)\n").unwrap();
                    }
                }
            }
            zip.finish().unwrap();
            path
        };
        let good = write("good.zip", &[("plugin.json", None), ("lib/a.py", None)]);
        let into = dir.join("good");
        std::fs::create_dir(&into).unwrap();
        unpack_zip(&good, &into).unwrap();
        assert_eq!(std::fs::read(into.join("lib/a.py")).unwrap(), b"print(1)\n");

        for (name, entries) in [
            ("dots.zip", vec![("../escaped.py", None)]),
            ("absolute.zip", vec![("/escaped.py", None)]),
            (
                "link.zip",
                vec![("plugin.json", None), ("evil", Some("/etc/passwd"))],
            ),
        ] {
            let archive = write(name, &entries);
            let into = dir.join(format!("{name}-out"));
            std::fs::create_dir(&into).unwrap();
            assert!(
                matches!(unpack_zip(&archive, &into), Err(UnpackError::Content(_))),
                "{name}"
            );
        }
        assert!(!dir.join("escaped.py").exists());

        let not_zip = dir.join("plain.zip");
        std::fs::write(&not_zip, b"not a zip").unwrap();
        let into = dir.join("plain-out");
        std::fs::create_dir(&into).unwrap();
        assert!(matches!(
            unpack_zip(&not_zip, &into),
            Err(UnpackError::Content(_))
        ));

        // 中心目录合法但条目 Deflate 比特流损坏：归为包内容错误而非本机磁盘错误
        let mut corrupted_bytes = std::fs::read(&good).unwrap();
        let data_offset = 30 + "plugin.json".len();
        corrupted_bytes[data_offset] = 0xff;
        corrupted_bytes[data_offset + 1] = 0xff;
        let corrupt_deflate = dir.join("corrupt-deflate.zip");
        std::fs::write(&corrupt_deflate, corrupted_bytes).unwrap();
        let corrupt_into = dir.join("corrupt-deflate-out");
        std::fs::create_dir(&corrupt_into).unwrap();
        assert!(matches!(
            unpack_zip(&corrupt_deflate, &corrupt_into),
            Err(UnpackError::Content(_))
        ));
    }

    /// 复制目录跳过隐藏的条目与 `__pycache__`，遇到链接即拒绝。
    #[cfg(unix)]
    #[test]
    fn copying_a_dir_skips_hidden_entries_and_refuses_links() {
        let dir = dir("copy");
        let from = dir.join("from");
        std::fs::create_dir_all(from.join("lib")).unwrap();
        std::fs::create_dir_all(from.join(".git")).unwrap();
        std::fs::create_dir_all(from.join("__pycache__")).unwrap();
        std::fs::write(from.join("plugin.json"), b"{}").unwrap();
        std::fs::write(from.join("lib/a.py"), b"x").unwrap();
        std::fs::write(from.join(".git/HEAD"), b"x").unwrap();
        copy_dir(&from, &dir.join("into")).unwrap();
        assert!(dir.join("into/lib/a.py").is_file());
        assert!(!dir.join("into/.git").exists());
        assert!(!dir.join("into/__pycache__").exists());

        std::os::unix::fs::symlink("/etc/passwd", from.join("evil")).unwrap();
        assert!(matches!(
            copy_dir(&from, &dir.join("again")),
            Err(UnpackError::Content(_))
        ));
    }
}
