//! Windows 命令行编码、大小写不敏感环境块组装与确定性 128-bit 隔离会话 SID 派生（纯计算，全平台参与单元测试）。

#[cfg(any(windows, test))]
use std::collections::{BTreeMap, BTreeSet};
#[cfg(any(windows, test))]
use std::ffi::{OsStr, OsString};
#[cfg(any(windows, test))]
use std::io;
#[cfg(any(windows, test))]
use std::path::Path;

#[cfg(any(windows, test))]
use sha2::{Digest as _, Sha256};

/// 将 UTF-16 单元序列中的合法字符折叠为统一大写键，同时原样保留未配对代理项（unpaired surrogate），杜绝 `U+FFFD` 替换碰撞。
#[cfg(any(windows, test))]
pub(crate) fn fold_env_key_utf16(units: &[u16]) -> Vec<u16> {
    let mut out = Vec::with_capacity(units.len());
    let mut buf = [0u16; 2];
    for item in char::decode_utf16(units.iter().copied()) {
        match item {
            Ok(ch) => {
                for upper in ch.to_uppercase() {
                    out.extend_from_slice(upper.encode_utf16(&mut buf));
                }
            }
            Err(unpaired) => out.push(unpaired.unpaired_surrogate()),
        }
    }
    out
}

/// 按 Windows UCRT / `CommandLineToArgvW` 规则将可执行程序路径与参数数组编码为以 NUL 结尾的 UTF-16 命令行。
#[cfg(any(windows, test))]
pub(crate) fn encode_command_line_utf16(
    program_units: &[u16],
    args_units: &[Vec<u16>],
) -> io::Result<Vec<u16>> {
    if program_units.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "可执行程序路径不能为空",
        ));
    }
    if program_units.contains(&0) || program_units.contains(&(b'"' as u16)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "可执行程序路径包含非法字符（NUL 或双引号）",
        ));
    }
    for arg in args_units {
        if arg.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "命令行参数包含内嵌 NUL 字节",
            ));
        }
    }

    let mut out = Vec::with_capacity(program_units.len() + args_units.len() * 16 + 4);
    out.push(b'"' as u16);
    out.extend_from_slice(program_units);
    out.push(b'"' as u16);

    for arg in args_units {
        out.push(b' ' as u16);
        append_arg_utf16(&mut out, arg);
    }
    out.push(0);
    Ok(out)
}

#[cfg(any(windows, test))]
fn append_arg_utf16(out: &mut Vec<u16>, arg: &[u16]) {
    let needs_quote = arg.is_empty()
        || arg.iter().any(|&c| {
            c == b' ' as u16
                || c == b'\t' as u16
                || c == b'\n' as u16
                || c == 0x000b
                || c == b'"' as u16
        });
    if !needs_quote {
        out.extend_from_slice(arg);
        return;
    }

    out.push(b'"' as u16);
    let mut backslashes = 0usize;
    for &ch in arg {
        if ch == b'\\' as u16 {
            backslashes += 1;
        } else if ch == b'"' as u16 {
            out.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2 + 1));
            out.push(b'"' as u16);
            backslashes = 0;
        } else {
            if backslashes > 0 {
                out.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
                backslashes = 0;
            }
            out.push(ch);
        }
    }
    if backslashes > 0 {
        out.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2));
    }
    out.push(b'"' as u16);
}

/// 构造传给 `CreateProcess*`（`CREATE_UNICODE_ENVIRONMENT`）的双 NUL 结尾 UTF-16 环境变量块。
///
/// 当 `env_clear == true` 时不继承父进程环境变量；但若调用方未显式设置也未显式移除 `SystemRoot`，
/// 会从 `inherited` 中保留 `SystemRoot`（Windows WinSock `ws2_32.dll` 与 CNG `bcrypt.dll` 初始化定位系统目录所必需，不暴露 `PATH` 或用户变量）。
#[cfg(any(windows, test))]
pub(crate) fn build_env_block_utf16<F>(
    env_clear: bool,
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
    removals: &BTreeSet<OsString>,
    overrides: &BTreeMap<OsString, OsString>,
    mut to_utf16: F,
) -> io::Result<Vec<u16>>
where
    F: FnMut(&OsStr) -> Vec<u16>,
{
    let removed_folded: BTreeSet<Vec<u16>> = removals
        .iter()
        .map(|k| fold_env_key_utf16(&to_utf16(k.as_os_str())))
        .collect();
    let sysroot_key = fold_env_key_utf16(&[
        b'S' as u16,
        b'Y' as u16,
        b'S' as u16,
        b'T' as u16,
        b'E' as u16,
        b'M' as u16,
        b'R' as u16,
        b'O' as u16,
        b'O' as u16,
        b'T' as u16,
    ]);

    let mut map: BTreeMap<Vec<u16>, (Vec<u16>, Vec<u16>)> = BTreeMap::new();
    for (k, v) in inherited {
        let ku = to_utf16(k.as_os_str());
        let vu = to_utf16(v.as_os_str());
        if ku.is_empty() || ku.contains(&0) || ku.contains(&(b'=' as u16)) || vu.contains(&0) {
            continue;
        }
        let folded = fold_env_key_utf16(&ku);
        if removed_folded.contains(&folded) {
            continue;
        }
        if env_clear && folded != sysroot_key {
            continue;
        }
        map.insert(folded, (ku, vu));
    }

    for (k, v) in overrides {
        let ku = to_utf16(k.as_os_str());
        let vu = to_utf16(v.as_os_str());
        if ku.is_empty() || ku.contains(&0) || ku.contains(&(b'=' as u16)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "环境变量名不能为空，且不得包含 '=' 或 NUL",
            ));
        }
        if vu.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "环境变量值不得包含 NUL",
            ));
        }
        let folded = fold_env_key_utf16(&ku);
        map.insert(folded, (ku, vu));
    }

    let mut block = Vec::new();
    for (_folded, (ku, vu)) in map {
        block.extend_from_slice(&ku);
        block.push(b'=' as u16);
        block.extend_from_slice(&vu);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

/// 从当前用户 SID 字节、访问角色标签与规范化路径派生确定性的 4 段非域子权威 `(s1, s2, s3, s4)`（对应 `S-1-5-21-s1-s2-s3-s4`）。
///
/// 若前 3 段恰与当前机器账户域前缀 `machine_prefix` 相同，自动异或固定魔数避让，从数学上保证永不与本机任何真实本地账户或组 SID 重合。
#[cfg(any(windows, test))]
pub(crate) fn derive_sandbox_subauthorities(
    user_sid_bytes: &[u8],
    machine_prefix: Option<(u32, u32, u32)>,
    role_tag: &[u8],
    canonical_path: &Path,
) -> [u32; 4] {
    let raw = canonical_path.to_string_lossy();
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.into_owned()
    };
    let normalized = stripped
        .trim_end_matches(['/', '\\'])
        .replace('/', "\\")
        .to_lowercase();

    let mut hasher = Sha256::new();
    hasher.update(b"solen-win-sandbox-sid-v1\0");
    hasher.update((user_sid_bytes.len() as u32).to_le_bytes());
    hasher.update(user_sid_bytes);
    hasher.update((role_tag.len() as u32).to_le_bytes());
    hasher.update(role_tag);
    for unit in normalized.encode_utf16() {
        hasher.update(unit.to_le_bytes());
    }
    let digest = hasher.finalize();

    let mut s1 = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]);
    let mut s2 = u32::from_le_bytes([digest[4], digest[5], digest[6], digest[7]]);
    let mut s3 = u32::from_le_bytes([digest[8], digest[9], digest[10], digest[11]]);
    let mut s4 = u32::from_le_bytes([digest[12], digest[13], digest[14], digest[15]]);

    if s1 == 0 {
        s1 = 1;
    }
    if s2 == 0 {
        s2 = 1;
    }
    if s3 == 0 {
        s3 = 1;
    }
    // 避开 Windows 内置高危 RID 区间（< 1000，如 500 Administrator、512 Domain Admins）
    if s4 < 1000 {
        s4 += 1000;
    }
    if machine_prefix == Some((s1, s2, s3)) {
        s1 ^= 0x534F_4C4E;
        if s1 == 0 {
            s1 = 0x534F_4C4E;
        }
    }
    [s1, s2, s3, s4]
}

/// 将 Windows ACE 访问掩码中的通用权限位（`GENERIC_*`）展开为文件对象具体访问位，供幂等快路径精确核对。
#[cfg(any(windows, test))]
pub(crate) const fn expand_file_generic_mask(mask: u32) -> u32 {
    const GENERIC_ALL: u32 = 0x1000_0000;
    const GENERIC_EXECUTE: u32 = 0x2000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const GENERIC_READ: u32 = 0x8000_0000;

    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    const FILE_GENERIC_READ: u32 = 0x0012_0089;
    const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
    const FILE_GENERIC_EXECUTE: u32 = 0x0012_00A0;

    let mut out = mask & 0x0FFF_FFFF;
    if (mask & GENERIC_ALL) != 0 {
        out |= FILE_ALL_ACCESS;
    }
    if (mask & GENERIC_READ) != 0 {
        out |= FILE_GENERIC_READ;
    }
    if (mask & GENERIC_WRITE) != 0 {
        out |= FILE_GENERIC_WRITE;
    }
    if (mask & GENERIC_EXECUTE) != 0 {
        out |= FILE_GENERIC_EXECUTE;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn command_line_escapes_spaces_quotes_and_trailing_backslashes() {
        let prog = utf16(r"C:\Program Files\Solen\python.exe");
        let args = vec![
            utf16("-I"),
            utf16(""),
            utf16(r"C:\Temp\dir with space\"),
            utf16(r#"a"b\"c"#),
            utf16("中文参数"),
        ];
        let encoded = encode_command_line_utf16(&prog, &args).unwrap();
        assert_eq!(*encoded.last().unwrap(), 0);
        let text = String::from_utf16(&encoded[..encoded.len() - 1]).unwrap();
        assert_eq!(
            text,
            r#""C:\Program Files\Solen\python.exe" -I "" "C:\Temp\dir with space\\" "a\"b\\\"c" 中文参数"#
        );

        // 拒绝包含引号或 NUL 的程序路径
        assert!(encode_command_line_utf16(&utf16(r#"C:\bad"py.exe"#), &[]).is_err());
        assert!(encode_command_line_utf16(&[b'a' as u16, 0], &[]).is_err());
    }

    #[test]
    fn env_block_folds_case_and_keeps_systemroot_on_clear() {
        let inherited = vec![
            (
                OsString::from("Path"),
                OsString::from(r"C:\Windows\System32"),
            ),
            (OsString::from("SystemRoot"), OsString::from(r"C:\Windows")),
            (
                OsString::from("Http_Proxy"),
                OsString::from("http://127.0.0.1:7890"),
            ),
        ];
        let mut removals = BTreeSet::new();
        removals.insert(OsString::from("HTTP_PROXY"));
        let mut overrides = BTreeMap::new();
        overrides.insert(OsString::from("EXPLICIT_ONLY"), OsString::from("kept"));

        let cleared = build_env_block_utf16(true, inherited.clone(), &removals, &overrides, |s| {
            s.to_string_lossy().encode_utf16().collect()
        })
        .unwrap();
        let entries: Vec<String> = String::from_utf16(&cleared)
            .unwrap()
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        assert_eq!(
            entries,
            vec!["EXPLICIT_ONLY=kept", r"SystemRoot=C:\Windows"]
        );

        let filtered = build_env_block_utf16(false, inherited, &removals, &overrides, |s| {
            s.to_string_lossy().encode_utf16().collect()
        })
        .unwrap();
        let entries2: Vec<String> = String::from_utf16(&filtered)
            .unwrap()
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        assert_eq!(
            entries2,
            vec![
                "EXPLICIT_ONLY=kept",
                r"Path=C:\Windows\System32",
                r"SystemRoot=C:\Windows",
            ]
        );
    }

    #[test]
    fn sandbox_sid_derivation_is_deterministic_canonical_and_collision_safe() {
        let user_bytes = [1u8, 5, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, 10, 0, 0, 0];
        let sub_a1 = derive_sandbox_subauthorities(
            &user_bytes,
            Some((10, 20, 30)),
            b"rw",
            Path::new(r"\\?\C:\Users\Haose\Data\SlotA\"),
        );
        let sub_a2 = derive_sandbox_subauthorities(
            &user_bytes,
            Some((10, 20, 30)),
            b"rw",
            Path::new(r"c:/users/haose/data/slota"),
        );
        assert_eq!(
            sub_a1, sub_a2,
            "同一路径不同大小写或 \\\\?\\ 前缀须派生相同 SID"
        );
        assert!(sub_a1[3] >= 1000);

        let sub_b = derive_sandbox_subauthorities(
            &user_bytes,
            Some((10, 20, 30)),
            b"rw",
            Path::new(r"c:/users/haose/data/slotb"),
        );
        assert_ne!(sub_a1, sub_b, "不同槽目录须派生不同 SID");

        // 强制模拟机器域前缀恰好命中哈希前 3 段时的异或避让
        let collided = derive_sandbox_subauthorities(
            &user_bytes,
            Some((sub_a1[0], sub_a1[1], sub_a1[2])),
            b"rw",
            Path::new(r"c:/users/haose/data/slota"),
        );
        assert_ne!(
            (collided[0], collided[1], collided[2]),
            (sub_a1[0], sub_a1[1], sub_a1[2])
        );

        let expanded = expand_file_generic_mask(0xA000_0000);
        assert_eq!(expanded & 0x0012_00A9, 0x0012_00A9);
        assert_eq!(expanded & 0x0000_0002, 0);
        assert_eq!(expand_file_generic_mask(0x1000_0000), 0x001F_01FF);
        assert_eq!(
            expand_file_generic_mask(0x4000_0000) & 0x0012_0116,
            0x0012_0116
        );
    }

    #[test]
    fn unpaired_utf16_surrogate_env_keys_do_not_collide() {
        let k1 = [b'k' as u16, b'_' as u16, 0xD800];
        let k2 = [b'K' as u16, b'_' as u16, 0xD801];
        let f1 = fold_env_key_utf16(&k1);
        let f2 = fold_env_key_utf16(&k2);
        assert_eq!(f1, vec![b'K' as u16, b'_' as u16, 0xD800]);
        assert_eq!(f2, vec![b'K' as u16, b'_' as u16, 0xD801]);
        assert_ne!(f1, f2);
    }
}
