//! 下载完成后的文件哈希校验：统一支持 SHA-256、SHA-1、MD5 与 GCID（迅雷/PikPak 分块 SHA-1 树哈希），
//! 以及与期望值的即时比对。

use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;
use std::time::{Duration, Instant};

use hs_m3u8_core::CancellationToken;
use md5::{Digest as _, Md5};
use sha1::Sha1;
use sha2::Sha256;

/// GCID 最小块大小：256 KiB。
const GCID_MIN_PIECE: u64 = 0x40000;
/// GCID 最大块大小：2 MiB。
const GCID_MAX_PIECE: u64 = 0x20_0000;
/// GCID 块数超过该阈值时块大小翻倍（直到 [`GCID_MAX_PIECE`]）。
const GCID_MAX_PIECES: u64 = 0x200;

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

/// 宿主下载引擎统一支持的哈希算法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChecksumAlgorithm {
    Sha256,
    Sha1,
    Md5,
    Gcid,
}

impl ChecksumAlgorithm {
    pub fn code(self) -> &'static str {
        match self {
            ChecksumAlgorithm::Sha256 => "sha256",
            ChecksumAlgorithm::Sha1 => "sha1",
            ChecksumAlgorithm::Md5 => "md5",
            ChecksumAlgorithm::Gcid => "gcid",
        }
    }

    pub fn parse(code: &str) -> Option<Self> {
        match code.trim().to_ascii_lowercase().as_str() {
            "sha256" | "sha-256" => Some(ChecksumAlgorithm::Sha256),
            "sha1" | "sha-1" => Some(ChecksumAlgorithm::Sha1),
            "md5" => Some(ChecksumAlgorithm::Md5),
            "gcid" => Some(ChecksumAlgorithm::Gcid),
            _ => None,
        }
    }

    pub fn expected_hex_len(self) -> usize {
        match self {
            ChecksumAlgorithm::Sha256 => 64,
            ChecksumAlgorithm::Sha1 | ChecksumAlgorithm::Gcid => 40,
            ChecksumAlgorithm::Md5 => 32,
        }
    }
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
    /// 输入不是合法的哈希十六进制串
    Invalid,
}

/// 计算总长 `size` 字节文件对应的 GCID 分块大小：从 256 KiB 起，`size > piece * 512` 时翻倍，最大 2 MiB。
pub fn gcid_piece_size(size: u64) -> u64 {
    let mut piece = GCID_MIN_PIECE;
    while u128::from(size) > u128::from(piece) * u128::from(GCID_MAX_PIECES)
        && piece < GCID_MAX_PIECE
    {
        piece <<= 1;
    }
    piece
}

/// 逐段喂入文件内容计算 GCID（分块 SHA-1 树哈希：每块 SHA-1 的 20 字节原始摘要依次拼接后再做一次 SHA-1）。
pub struct Gcid {
    piece: u64,
    total: Sha1,
    block: Sha1,
    filled: u64,
}

impl Gcid {
    /// 按文件总字节数 `size` 初始化 GCID 计算器。
    pub fn new(size: u64) -> Self {
        Self {
            piece: gcid_piece_size(size),
            total: Sha1::new(),
            block: Sha1::new(),
            filled: 0,
        }
    }

    /// 喂入连续的数据块。
    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let room = self.piece - self.filled;
            let take = usize::try_from(room).map_or(data.len(), |room| room.min(data.len()));
            let (head, rest) = data.split_at(take);
            self.block.update(head);
            self.filled += head.len() as u64;
            data = rest;
            if self.filled == self.piece {
                self.close_block();
            }
        }
    }

    /// 返回 40 位小写十六进制 GCID 摘要（空文件为空串 SHA-1）。
    pub fn finish(mut self) -> String {
        if self.filled > 0 {
            self.close_block();
        }
        hex_lower(&self.total.finalize())
    }

    fn close_block(&mut self) {
        let block = std::mem::replace(&mut self.block, Sha1::new());
        self.total.update(block.finalize());
        self.filled = 0;
    }
}

/// 计算字节切片的小写十六进制 SHA-256 摘要。
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

/// 从用户粘贴或元数据中提取纯小写十六进制哈希串（支持 `sha256:` / `sha1:` / `md5:` / `gcid:` 前缀或 `sha256sum` 格式）。
pub fn parse_expected(input: &str) -> Option<(ChecksumAlgorithm, String)> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (explicit, candidate) = if let Some((lhs, rhs)) = trimmed.rsplit_once('=') {
        let lhs_lower = lhs.trim().to_ascii_lowercase();
        let algo = if lhs_lower.starts_with("sha256") || lhs_lower.starts_with("sha-256") {
            Some(ChecksumAlgorithm::Sha256)
        } else if lhs_lower.starts_with("sha1") || lhs_lower.starts_with("sha-1") {
            Some(ChecksumAlgorithm::Sha1)
        } else if lhs_lower.starts_with("md5") {
            Some(ChecksumAlgorithm::Md5)
        } else if lhs_lower.starts_with("gcid") {
            Some(ChecksumAlgorithm::Gcid)
        } else {
            None
        };
        (algo, rhs.trim())
    } else if let Some(rest) = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .or_else(|| trimmed.strip_prefix("sha-256:"))
        .or_else(|| trimmed.strip_prefix("SHA-256:"))
    {
        (Some(ChecksumAlgorithm::Sha256), rest.trim())
    } else if let Some(rest) = trimmed
        .strip_prefix("sha1:")
        .or_else(|| trimmed.strip_prefix("SHA1:"))
        .or_else(|| trimmed.strip_prefix("sha-1:"))
        .or_else(|| trimmed.strip_prefix("SHA-1:"))
    {
        (Some(ChecksumAlgorithm::Sha1), rest.trim())
    } else if let Some(rest) = trimmed
        .strip_prefix("gcid:")
        .or_else(|| trimmed.strip_prefix("GCID:"))
    {
        (Some(ChecksumAlgorithm::Gcid), rest.trim())
    } else if let Some(rest) = trimmed
        .strip_prefix("md5:")
        .or_else(|| trimmed.strip_prefix("MD5:"))
    {
        (Some(ChecksumAlgorithm::Md5), rest.trim())
    } else {
        (None, trimmed.split_whitespace().next().unwrap_or(""))
    };
    let hex: String = candidate
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match (explicit, hex.len()) {
        (Some(ChecksumAlgorithm::Sha256) | None, 64) => Some((ChecksumAlgorithm::Sha256, hex)),
        (Some(ChecksumAlgorithm::Sha1) | None, 40) => Some((ChecksumAlgorithm::Sha1, hex)),
        (Some(ChecksumAlgorithm::Gcid), 40) => Some((ChecksumAlgorithm::Gcid, hex)),
        (Some(ChecksumAlgorithm::Md5) | None, 32) => Some((ChecksumAlgorithm::Md5, hex)),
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
        ChecksumAlgorithm::Sha1 | ChecksumAlgorithm::Gcid => None,
    };
    match computed {
        Some(value) if value.eq_ignore_ascii_case(&hex) => ChecksumMatch::Matched(algo),
        Some(_) => ChecksumMatch::Mismatched(algo),
        None => ChecksumMatch::Pending(algo),
    }
}

/// 在阻塞线程中流式计算单个文件的 SHA-256（及可选 MD5）哈希，每 100ms 汇报一次进度 `(done, total)`；被取消时返回 `ErrorKind::Interrupted`。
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

/// 在阻塞线程中按指定算法（`md5` / `sha1` / `sha256` / `gcid`）流式计算文件摘要，并核对实际字节长度是否等于 `expected_size`。
///
/// 返回 `Ok(Ok(hex))` 表示长度匹配并算出摘要，`Ok(Err(actual_bytes))` 表示实际读取字节数不等于 `expected_size`。
pub fn compute_algorithm(
    path: &Path,
    algorithm: ChecksumAlgorithm,
    expected_size: Option<u64>,
    cancel: &CancellationToken,
    mut on_progress: impl FnMut(u64),
) -> io::Result<Result<String, u64>> {
    let mut file = File::open(path)?;
    let file_len = expected_size.unwrap_or(file.metadata()?.len());
    enum Hasher {
        Sha256(Sha256),
        Sha1(Sha1),
        Md5(Md5),
        Gcid(Gcid),
    }
    let mut hasher = match algorithm {
        ChecksumAlgorithm::Sha256 => Hasher::Sha256(Sha256::new()),
        ChecksumAlgorithm::Sha1 => Hasher::Sha1(Sha1::new()),
        ChecksumAlgorithm::Md5 => Hasher::Md5(Md5::new()),
        ChecksumAlgorithm::Gcid => Hasher::Gcid(Gcid::new(file_len)),
    };
    let mut buf = vec![0u8; 1 << 20];
    let mut read_total = 0u64;
    let mut last_report = Instant::now();
    loop {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "校验已取消"));
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        match &mut hasher {
            Hasher::Sha256(h) => h.update(chunk),
            Hasher::Sha1(h) => h.update(chunk),
            Hasher::Md5(h) => h.update(chunk),
            Hasher::Gcid(h) => h.update(chunk),
        }
        read_total = read_total.saturating_add(n as u64);
        if last_report.elapsed() >= std::time::Duration::from_millis(100) {
            last_report = Instant::now();
            on_progress(read_total);
        }
    }
    on_progress(read_total);
    if let Some(expected) = expected_size
        && read_total != expected
    {
        return Ok(Err(read_total));
    }
    let hex = match hasher {
        Hasher::Sha256(h) => hex_lower(&h.finalize()),
        Hasher::Sha1(h) => hex_lower(&h.finalize()),
        Hasher::Md5(h) => hex_lower(&h.finalize()),
        Hasher::Gcid(h) => h.finish(),
    };
    Ok(Ok(hex))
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

    fn sample_bytes(len: usize) -> Vec<u8> {
        (0..len).map(|i| ((i * 31 + 7) % 251) as u8).collect()
    }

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

        // 统一算法计算接口覆盖 md5 / sha1 / sha256 / gcid
        assert_eq!(
            compute_algorithm(&file, ChecksumAlgorithm::Sha256, Some(11), &cancel, |_| {})
                .unwrap()
                .unwrap(),
            sha
        );
        assert_eq!(
            compute_algorithm(&file, ChecksumAlgorithm::Md5, Some(11), &cancel, |_| {})
                .unwrap()
                .unwrap(),
            md5
        );
        let sha1_val = compute_algorithm(&file, ChecksumAlgorithm::Sha1, Some(11), &cancel, |_| {})
            .unwrap()
            .unwrap();
        assert_eq!(sha1_val.len(), 40);
        assert_eq!(
            parse_expected(&format!("sha1:{sha1_val}")),
            Some((ChecksumAlgorithm::Sha1, sha1_val))
        );
        let gcid_val = compute_algorithm(&file, ChecksumAlgorithm::Gcid, Some(11), &cancel, |_| {})
            .unwrap()
            .unwrap();
        assert_eq!(gcid_val.len(), 40);
        assert_eq!(
            parse_expected(&format!("gcid:{gcid_val}")),
            Some((ChecksumAlgorithm::Gcid, gcid_val))
        );
        assert_eq!(
            compute_algorithm(&file, ChecksumAlgorithm::Gcid, Some(99), &cancel, |_| {}).unwrap(),
            Err(11)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn gcid_matches_reference_vectors_and_piece_boundaries() {
        let cases = [
            (0, "da39a3ee5e6b4b0d3255bfef95601890afd80709"),
            (1, "8aacfde27b33a25ea9797815353fa580f744b3cb"),
            (262_144, "b21dcbd82929f47758eb01e52490f8a500d96d6c"),
            (262_145, "6805ed701e6ea96597858628f8999a955d441d9d"),
            (1_048_579, "92c310e1038a4c106fd2a55c8695156b8565589f"),
        ];
        for (len, expected) in cases {
            let content = sample_bytes(len);
            let mut whole = Gcid::new(len as u64);
            whole.update(&content);
            assert_eq!(whole.finish(), expected, "{len} 字节");
        }
        const MIB: u64 = 1 << 20;
        assert_eq!(gcid_piece_size(128 * MIB), 256 * 1024);
        assert_eq!(gcid_piece_size(128 * MIB + 1), 512 * 1024);
        assert_eq!(gcid_piece_size(512 * MIB + 1), 2 * MIB);
    }
}
