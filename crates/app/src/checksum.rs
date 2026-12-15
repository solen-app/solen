//! 下载完成后的文件哈希校验：支持 SHA-256、SHA-256 与 MD5，以及与期望值的即时比对。

use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;
use std::time::{Duration, Instant};

use hs_m3u8_core::CancellationToken;
use md5::{Digest as _, Md5};
use sha2::Sha256;

/// 完成后校验模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChecksumMode {
    /// 只算 SHA-256（默认）
    #[default]
    Sha256,
    /// 同时算 SHA-256 与 MD5
    Sha256AndMd5,
    /// 不计算
    Off,
}

impl ChecksumMode {
    pub fn code(self) -> &'static str {
        match self {
            ChecksumMode::Sha256 => "sha256",
            ChecksumMode::Sha256AndMd5 => "sha256-md5",
            ChecksumMode::Off => "off",
        }
    }

    pub fn parse(code: &str) -> Option<ChecksumMode> {
        match code {
            "sha256" => Some(ChecksumMode::Sha256),
            "sha256-md5" => Some(ChecksumMode::Sha256AndMd5),
            "off" => Some(ChecksumMode::Off),
            _ => None,
        }
    }
}

/// 哈希算法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChecksumAlgorithm {
    Sha256,
    Md5,
}

/// 已算出的单文件哈希值（小写十六进制）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checksums {
    pub sha256: Option<String>,
    pub md5: Option<String>,
}

impl Checksums {
    pub fn is_empty(&self) -> bool {
        self.sha256.is_none() && self.md5.is_none()
    }
}

/// 与期望值比对的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChecksumMatch {
    /// 尚未输入有效期望值（空串）
    Empty,
    /// 一致
    Matched(ChecksumAlgorithm),
    /// 不一致（算法已知）
    Mismatched(ChecksumAlgorithm),
    /// 期望值格式合法但本地尚未算出对应算法
    Pending(ChecksumAlgorithm),
    /// 输入不是合法的 32 位 MD5 或 64 位 SHA-256 十六进制串
    Invalid,
}

/// 计算字节切片的小写十六进制 SHA-256 摘要。
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// 从用户粘贴或元数据中提取纯小写十六进制哈希串（允许带 `sha256:` / `md5:` 前缀或 `sha256sum` 附带的文件名）。
pub fn parse_expected(input: &str) -> Option<(ChecksumAlgorithm, String)> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    // 兼容 `sha256:<hex>`、`SHA256 (<file>) = <hex>`、`md5:<hex>`、`<hex>  <file>`
    let candidate = if let Some((_, rhs)) = trimmed.rsplit_once('=') {
        rhs.trim()
    } else if let Some(rest) = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .or_else(|| trimmed.strip_prefix("sha-256:"))
        .or_else(|| trimmed.strip_prefix("SHA-256:"))
        .or_else(|| trimmed.strip_prefix("md5:"))
        .or_else(|| trimmed.strip_prefix("MD5:"))
    {
        rest.trim()
    } else {
        trimmed.split_whitespace().next().unwrap_or("")
    };
    let hex: String = candidate
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        64 => Some((ChecksumAlgorithm::Sha256, hex)),
        32 => Some((ChecksumAlgorithm::Md5, hex)),
        _ => None,
    }
}

/// 核对用户输入的期望值与已算出的哈希。
pub fn compare(actual: &Checksums, expected: &str) -> ChecksumMatch {
    if expected.trim().is_empty() {
        return ChecksumMatch::Empty;
    }
    let Some((algo, hex)) = parse_expected(expected) else {
        return ChecksumMatch::Invalid;
    };
    let computed = match algo {
        ChecksumAlgorithm::Sha256 => actual.sha256.as_deref(),
        ChecksumAlgorithm::Md5 => actual.md5.as_deref(),
    };
    match computed {
        Some(value) if value.eq_ignore_ascii_case(&hex) => ChecksumMatch::Matched(algo),
        Some(_) => ChecksumMatch::Mismatched(algo),
        None => ChecksumMatch::Pending(algo),
    }
}

/// 在阻塞线程中流式计算单个文件的哈希，每 100ms 汇报一次进度 `(done, total)`；被取消时返回 `ErrorKind::Interrupted`。
pub fn compute(
    path: &Path,
    mode: ChecksumMode,
    cancel: &CancellationToken,
    mut on_progress: impl FnMut(u64, u64),
) -> io::Result<Checksums> {
    if mode == ChecksumMode::Off {
        return Ok(Checksums::default());
    }
    let mut file = File::open(path)?;
    let total = file.metadata()?.len();
    let mut sha = Sha256::new();
    let mut md5 = (mode == ChecksumMode::Sha256AndMd5).then(Md5::new);
    let mut buf = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    let mut last_report = Instant::now();
    on_progress(0, total);
    loop {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "校验已取消"));
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        sha.update(chunk);
        if let Some(hasher) = &mut md5 {
            hasher.update(chunk);
        }
        done = done.saturating_add(n as u64);
        if last_report.elapsed() >= Duration::from_millis(100) {
            on_progress(done, total);
            last_report = Instant::now();
        }
    }
    on_progress(done, total);
    Ok(Checksums {
        sha256: Some(hex_lower(&sha.finalize())),
        md5: md5.map(|h| hex_lower(&h.finalize())),
    })
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_and_compare_hashes() {
        let dir = std::env::temp_dir().join(format!("solen-checksum-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hello.bin");
        std::fs::write(&file, b"hello solen").unwrap();
        let cancel = CancellationToken::new();
        let sums = compute(&file, ChecksumMode::Sha256AndMd5, &cancel, |_, _| {}).unwrap();
        let sha = sums.sha256.clone().unwrap();
        let md5 = sums.md5.clone().unwrap();
        assert_eq!(sha.len(), 64);
        assert_eq!(md5.len(), 32);
        assert_eq!(
            compare(
                &sums,
                &format!("SHA256 (hello.bin) = {}", sha.to_uppercase())
            ),
            ChecksumMatch::Matched(ChecksumAlgorithm::Sha256)
        );
        assert_eq!(
            compare(&sums, &format!("{md5}  hello.bin")),
            ChecksumMatch::Matched(ChecksumAlgorithm::Md5)
        );
        assert_eq!(
            compare(&sums, &"0".repeat(64)),
            ChecksumMatch::Mismatched(ChecksumAlgorithm::Sha256)
        );
        assert_eq!(compare(&sums, "not-a-hash"), ChecksumMatch::Invalid);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
