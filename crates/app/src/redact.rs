//! 统一敏感信息脱敏：供诊断包导出与崩溃日志共用。
//!
//! 覆盖以下敏感向量：
//! - URL 中的 `userinfo`（`scheme://user:pass@host` 及百分号编码形态）与预签名 / 认证查询参数（`token`、`sig`、
//!   `signature`、`X-Amz-*`、`key`、`auth`、`password`、`secret`、`access_token`、`hdnts`、`Policy`、
//!   `Key-Pair-Id`、`passkey`、`authkey` 等，含 fragment、连字符写法、百分号编码片段及磁力链接内的 `tr`/`ws`/`as`/`xs`）；
//! - HTTP 头（`Authorization`、`Proxy-Authorization`、`Cookie`、`Set-Cookie`、`X-Api-Key`、`X-Auth-Token`、
//!   `X-Captcha-Token` 等）与 cURL 凭据参数（`-u` / `--user` / `-U` / `--proxy-user` / `-b` / `--cookie` /
//!   `--oauth2-bearer`，含短选项连写）；
//! - Bearer / Basic / OAuth / Digest 认证令牌、JWT 以及常见平台 API 令牌；
//! - JSON（含转义 `\"key\":\"val\"`）/ KV / Rust Debug 输出中的敏感字段（含 PikPak 凭据、控制协议令牌、账号标识与联系方式）；
//! - 本地用户主目录路径（含 `file://` URL 与跨平台大小写/扩展路径前缀规范化）。

use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};

use hs_m3u8_core::Url;

/// 脱敏后的统一占位文本。
pub const REDACTED: &str = "<redacted>";

/// 需要整值脱敏的 HTTP 头名（全小写，含冒号）。
const SENSITIVE_HEADERS: &[&str] = &[
    "authorization:",
    "proxy-authorization:",
    "cookie:",
    "set-cookie:",
    "x-api-key:",
    "x-auth-token:",
    "x-access-token:",
    "x-captcha-token:",
    "x-session-token:",
    "x-csrf-token:",
    "x-xsrf-token:",
    "x-amz-security-token:",
    "x-amz-credential:",
    "x-amz-signature:",
    "x-solen-token:",
];

/// 需要脱敏的 URL 查询参数名与 KV 键名（全小写且连字符已归一化为下划线）。
const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "token",
    "access_token",
    "refresh_token",
    "id_token",
    "auth_token",
    "session_token",
    "csrf_token",
    "xsrf_token",
    "captcha_token",
    "control_token",
    "aria2_token",
    "mcp_token",
    "sub_token",
    "sig",
    "signature",
    "sign",
    "key",
    "api_key",
    "apikey",
    "api_hash",
    "api_token",
    "secret",
    "client_secret",
    "auth",
    "authorization",
    "proxy_authorization",
    "password",
    "passwd",
    "pwd",
    "pass",
    "passkey",
    "authkey",
    "torrent_pass",
    "cookie",
    "cookies",
    "set_cookie",
    "session",
    "sessionid",
    "session_id",
    "sid",
    "jwt",
    "bearer",
    "credential",
    "credentials",
    "hdnts",
    "hdnea",
    "policy",
    "key_pair_id",
    "q_signature",
    "q_ak",
    "q_sign_time",
    "q_key_time",
    "q_url_param_list",
    "q_header_list",
    "ossaccesskeyid",
    "googleaccessid",
    "awsaccesskeyid",
    "security_token",
    "device_id",
    "account_id",
    "pikpak_user",
    "user_id",
    "username",
    "phone",
    "email",
    "handle",
    "x_api_key",
    "x_auth_token",
    "x_access_token",
    "x_captcha_token",
    "x_session_token",
    "x_csrf_token",
    "x_xsrf_token",
    "x_solen_token",
];

/// 需要脱敏的参数/键名前缀（全小写且连字符已归一化为下划线）。
const SENSITIVE_KEY_PREFIXES: &[&str] = &[
    "x_amz_",
    "x_goog_",
    "x_oss_",
    "x_cos_",
    "x_qiniu_",
    "x_ms_",
    "x_auth_",
    "x_api_",
    "x_session_",
    "x_csrf_",
    "x_xsrf_",
    "x_captcha_",
    "x_access_",
    "x_solen_",
];

/// 判断参数名或字段名（大小写不敏感，`-` 与 `_` 等价）是否属于敏感键。
pub fn is_sensitive_key(key: &str) -> bool {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return false;
    }
    let mut normalized = [0u8; 64];
    for (dst, &b) in normalized.iter_mut().zip(trimmed.as_bytes()) {
        *dst = if b == b'-' {
            b'_'
        } else {
            b.to_ascii_lowercase()
        };
    }
    let Ok(norm) = std::str::from_utf8(&normalized[..trimmed.len()]) else {
        return false;
    };
    if SENSITIVE_QUERY_KEYS.contains(&norm) {
        return true;
    }
    SENSITIVE_KEY_PREFIXES
        .iter()
        .any(|prefix| norm.starts_with(prefix))
}

/// 对解析成功的 [`Url`] 做彻底脱敏：
/// - 剥离 `username` / `password`（替换为 `<redacted>@`）；
/// - 脱敏查询参数与 fragment 中的敏感键值对与内嵌令牌；
/// - 对 `magnet:` 链接中的 `tr`/`ws`/`as`/`xs` URL 递归脱敏，防止私有 PT tracker 或 web seed 泄露凭据。
pub fn redact_url(url: &Url) -> String {
    redact_url_with_home(url, None)
}

/// 同 [`redact_url`]，额外脱敏 `file://` URL 或路径文本中的本机用户主目录前缀。
pub fn redact_url_with_home(url: &Url, home: Option<&Path>) -> String {
    if url.scheme() == "file"
        && let Ok(file_path) = url.to_file_path()
    {
        return format!("file://{}", redact_path(&file_path, home));
    }
    let mut out = String::with_capacity(url.as_str().len());
    out.push_str(url.scheme());
    out.push(':');
    if url.has_authority() {
        out.push_str("//");
        if !url.username().is_empty() || url.password().is_some() {
            out.push_str(REDACTED);
            out.push('@');
        }
        if let Some(host) = url.host_str() {
            out.push_str(host);
        }
        if let Some(port) = url.port() {
            use std::fmt::Write as _;
            let _ = write!(out, ":{port}");
        }
    }
    out.push_str(&redact_text_with_home(url.path(), home));
    if let Some(query) = url.query() {
        out.push('?');
        out.push_str(&redact_query_string(query, url.scheme() == "magnet", home));
    }
    if let Some(fragment) = url.fragment() {
        out.push('#');
        out.push_str(&redact_query_string(fragment, false, home));
    }
    out
}

/// 脱敏路径字符串：将当前用户主目录前缀替换为 `~`（在 macOS / Windows 上大小写不敏感并兼容 `\\?\` 前缀），
/// 并对其余片段应用文本脱敏。
pub fn redact_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home
        && let Some(rel) = strip_prefix_platform(path, home)
    {
        if rel.as_os_str().is_empty() {
            return "~".to_owned();
        }
        let normalized = rel.to_string_lossy().replace('\\', "/");
        return format!("~/{}", redact_text(&normalized));
    }
    redact_text(&path.to_string_lossy())
}

/// 跨平台前缀剥离：在 macOS 与 Windows 上对路径组件大小写不敏感，并忽略 Windows `\\?\` 扩展路径前缀。
pub(crate) fn strip_prefix_platform(path: &Path, base: &Path) -> Option<PathBuf> {
    let path_comps = clean_components(path);
    let base_comps = clean_components(base);
    if base_comps.is_empty() || path_comps.len() < base_comps.len() {
        return None;
    }
    for (p, b) in path_comps.iter().zip(&base_comps) {
        if !components_equal(p, b) {
            return None;
        }
    }
    let mut rel = PathBuf::new();
    for comp in &path_comps[base_comps.len()..] {
        rel.push(comp);
    }
    Some(rel)
}

fn clean_components(path: &Path) -> Vec<String> {
    let raw = path.to_string_lossy();
    let trimmed = raw
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_owned));
    let effective = trimmed.as_deref().map(Path::new).unwrap_or(path);
    let mut out: Vec<String> = Vec::new();
    let mut has_root = false;
    let mut normal_depth = 0usize;
    for comp in effective.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    out.pop();
                    normal_depth -= 1;
                } else if !has_root {
                    out.push("..".to_owned());
                }
            }
            Component::RootDir => {
                has_root = true;
                out.push("/".to_owned());
            }
            Component::Prefix(prefix) => {
                has_root = true;
                out.push(prefix.as_os_str().to_string_lossy().into_owned());
            }
            Component::Normal(seg) => {
                out.push(seg.to_string_lossy().into_owned());
                normal_depth += 1;
            }
        }
    }
    out
}

pub(crate) fn components_equal(a: &str, b: &str) -> bool {
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// 对任意文本（日志、错误消息、崩溃报告、配置字符串等）执行全向量脱敏。
pub fn redact_text(input: &str) -> String {
    redact_text_with_home(input, None)
}

/// 同 [`redact_text`]，同时将文本中出现的本机用户主目录前缀替换为 `~`。
pub fn redact_text_with_home(input: &str, home: Option<&Path>) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut current: Cow<'_, str> = Cow::Borrowed(input);
    current = apply_cow(current, redact_url_userinfo);
    current = apply_cow(current, redact_encoded_url_userinfo);
    current = apply_cow(current, redact_curl_flags);
    current = apply_cow(current, redact_all_headers);
    current = apply_cow(current, redact_all_auth_schemes);
    current = apply_cow(current, redact_structured_fields);
    current = apply_cow(current, redact_kv_params);
    current = apply_cow(current, redact_encoded_params);
    current = apply_cow(current, redact_jwt_tokens);
    current = apply_cow(current, redact_prefixed_tokens);
    if let Some(home) = home {
        current = apply_cow(current, |s| redact_home_in_text(s, home));
    }
    current.into_owned()
}

fn apply_cow<'a, F>(input: Cow<'a, str>, func: F) -> Cow<'a, str>
where
    F: FnOnce(&str) -> Option<String>,
{
    match func(input.as_ref()) {
        Some(updated) => Cow::Owned(updated),
        None => input,
    }
}

/// 将文本中出现的用户主目录路径（原写法、正斜杠写法与 JSON 转义写法）替换为 `~`。
fn redact_home_in_text(input: &str, home: &Path) -> Option<String> {
    let raw_home = home.to_string_lossy();
    let base = raw_home
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| raw_home.strip_prefix(r"\\?\").map(str::to_owned))
        .unwrap_or_else(|| raw_home.into_owned());
    let trimmed = base.trim_end_matches(['/', '\\']);
    if trimmed.len() < 3 {
        return None;
    }
    let mut needles = vec![trimmed.to_owned()];
    if trimmed.contains('\\') {
        needles.push(trimmed.replace('\\', r"\\"));
        needles.push(trimmed.replace('\\', "/"));
    }
    if let Ok(url) = Url::from_directory_path(home) {
        let u = url.as_str().trim_end_matches('/').to_owned();
        if let Some(path_part) = u.strip_prefix("file://")
            && path_part != trimmed
            && path_part.len() >= 3
        {
            needles.push(path_part.to_owned());
        }
    }

    let case_insensitive = cfg!(any(target_os = "macos", target_os = "windows"));
    let mut result: Option<String> = None;
    for needle in needles {
        let source = result.as_deref().unwrap_or(input);
        if let Some(replaced) = replace_home_prefix(source, &needle, case_insensitive) {
            result = Some(replaced);
        }
    }
    result
}

fn replace_home_prefix(input: &str, needle: &str, case_insensitive: bool) -> Option<String> {
    let haystack = if case_insensitive {
        Cow::Owned(input.to_ascii_lowercase())
    } else {
        Cow::Borrowed(input)
    };
    let needle_cmp = if case_insensitive {
        Cow::Owned(needle.to_ascii_lowercase())
    } else {
        Cow::Borrowed(needle)
    };
    let first = haystack.find(needle_cmp.as_ref())?;
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    let mut pos = first;
    let mut changed = false;
    loop {
        let end = pos + needle.len();
        let left_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric() && bytes[pos - 1] != b'_';
        let right_ok = end == bytes.len()
            || matches!(
                bytes[end],
                b'/' | b'\\'
                    | b' '
                    | b'\t'
                    | b'\r'
                    | b'\n'
                    | b'"'
                    | b'\''
                    | b')'
                    | b']'
                    | b'}'
                    | b','
                    | b';'
                    | b':'
                    | b'?'
                    | b'#'
            );
        if left_ok && right_ok {
            out.push_str(&input[cursor..pos]);
            out.push('~');
            cursor = end;
            changed = true;
        } else {
            out.push_str(&input[cursor..end]);
            cursor = end;
        }
        match haystack[cursor..].find(needle_cmp.as_ref()) {
            Some(rel) => pos = cursor + rel,
            None => break,
        }
    }
    if !changed {
        return None;
    }
    out.push_str(&input[cursor..]);
    Some(out)
}

fn redact_query_string(query: &str, is_magnet: bool, home: Option<&Path>) -> String {
    let mut out = String::with_capacity(query.len());
    for (idx, part) in query.split('&').enumerate() {
        if idx > 0 {
            out.push('&');
        }
        let Some((key, val)) = part.split_once('=') else {
            out.push_str(&redact_text_with_home(part, home));
            continue;
        };
        if is_magnet && matches!(key.to_ascii_lowercase().as_str(), "tr" | "ws" | "as" | "xs") {
            let decoded = percent_encoding::percent_decode_str(val).decode_utf8_lossy();
            let safe = if let Ok(nested_url) = Url::parse(&decoded) {
                redact_url_with_home(&nested_url, home)
            } else {
                redact_text_with_home(&decoded, home)
            };
            out.push_str(key);
            out.push('=');
            out.push_str(&safe);
        } else if is_sensitive_key(key) {
            out.push_str(key);
            out.push('=');
            out.push_str(REDACTED);
        } else {
            out.push_str(key);
            out.push('=');
            out.push_str(&redact_text_with_home(val, home));
        }
    }
    out
}

/// 遮盖任意 `scheme://user:pass@host` 中的 userinfo。
fn redact_url_userinfo(input: &str) -> Option<String> {
    if !input.contains("://") || !input.contains('@') {
        return None;
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut changed = false;
    while let Some(pos) = rest.find("://") {
        let after_scheme = pos + 3;
        out.push_str(&rest[..after_scheme]);
        rest = &rest[after_scheme..];
        let authority_end = rest
            .find([
                '/', '?', '#', ' ', '\t', '\r', '\n', '"', '\'', ')', ']', '>', ',', ';',
            ])
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at) = authority.rfind('@') {
            out.push_str(REDACTED);
            out.push('@');
            out.push_str(&authority[at + 1..]);
            changed = true;
        } else {
            out.push_str(authority);
        }
        rest = &rest[authority_end..];
    }
    if !changed {
        return None;
    }
    out.push_str(rest);
    Some(out)
}

/// 遮盖百分号编码嵌套链接里的 `scheme%3A%2F%2Fuser%3Apass%40host` 中的 userinfo。
fn redact_encoded_url_userinfo(input: &str) -> Option<String> {
    if !input.contains('%') {
        return None;
    }
    let lower = input.to_ascii_lowercase();
    if !lower.contains("%3a%2f%2f") || !lower.contains("%40") {
        return None;
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    let mut changed = false;
    while let Some(rel) = lower[cursor..].find("%3a%2f%2f") {
        let after_scheme = cursor + rel + 9;
        out.push_str(&input[cursor..after_scheme]);
        let mut auth_end = after_scheme;
        let lbytes = lower.as_bytes();
        while auth_end < lbytes.len() {
            if lbytes[auth_end..].starts_with(b"%2f")
                || lbytes[auth_end..].starts_with(b"%3f")
                || lbytes[auth_end..].starts_with(b"%23")
                || lbytes[auth_end..].starts_with(b"%26")
                || matches!(
                    lbytes[auth_end],
                    b'&' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b')' | b']' | b',' | b';'
                )
            {
                break;
            }
            auth_end += 1;
        }
        let authority_lower = &lower[after_scheme..auth_end];
        if let Some(at_rel) = authority_lower.rfind("%40") {
            out.push_str(REDACTED);
            out.push_str(&input[after_scheme + at_rel..auth_end]);
            changed = true;
        } else {
            out.push_str(&input[after_scheme..auth_end]);
        }
        cursor = auth_end;
    }
    if !changed {
        return None;
    }
    out.push_str(&input[cursor..]);
    Some(out)
}

/// 遮盖 cURL 命令行片段中的凭据参数值：`-u`/`--user`/`-U`/`--proxy-user`/`-b`/`--cookie`/`--oauth2-bearer`
/// （含短选项无空格连写如 `-ualice:pass`、`-bsid=xyz` 与 Windows cmd `^"..."^` 引号）。
fn redact_curl_flags(input: &str) -> Option<String> {
    if !input.contains('-') {
        return None;
    }
    let long_flags = ["--oauth2-bearer", "--proxy-user", "--cookie", "--user"];
    let short_flags = ["-u", "-U", "-b"];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    let mut changed = false;

    while cursor < bytes.len() {
        let at_boundary = cursor == 0
            || matches!(
                bytes[cursor - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b'(' | b'[' | b';'
            );
        if at_boundary && bytes[cursor] == b'-' {
            let mut matched: Option<(&str, bool)> = None;
            for &flag in &long_flags {
                if bytes[cursor..].starts_with(flag.as_bytes()) {
                    let after = cursor + flag.len();
                    if after < bytes.len() && matches!(bytes[after], b' ' | b'\t' | b'=') {
                        matched = Some((flag, false));
                        break;
                    }
                }
            }
            if matched.is_none() {
                for &flag in &short_flags {
                    if bytes[cursor..].starts_with(flag.as_bytes()) {
                        let after = cursor + flag.len();
                        if after < bytes.len() {
                            if matches!(bytes[after], b' ' | b'\t' | b'=') {
                                matched = Some((flag, false));
                                break;
                            }
                            // 短选项连写：仅在紧跟引号或凭据分隔符（-u/-U 含 `:`、-b 含 `=`）时触发，避免误伤 `-user` 等普通词
                            if is_attached_short_credential(flag, bytes, after) {
                                matched = Some((flag, true));
                                break;
                            }
                        }
                    }
                }
            }
            if let Some((flag, attached)) = matched {
                let after_flag = cursor + flag.len();
                out.push_str(&input[cursor..after_flag]);
                cursor = after_flag;
                if !attached {
                    if cursor < bytes.len() && bytes[cursor] == b'=' {
                        out.push('=');
                        cursor += 1;
                    } else {
                        while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
                            out.push(bytes[cursor] as char);
                            cursor += 1;
                        }
                    }
                }
                if cursor < bytes.len() && !matches!(bytes[cursor], b'\r' | b'\n') {
                    cursor = redact_shell_word(input, bytes, cursor, &mut out);
                    changed = true;
                }
                continue;
            }
        }
        let ch = input[cursor..].chars().next().unwrap_or('\0');
        out.push(ch);
        cursor += ch.len_utf8();
    }
    changed.then_some(out)
}

fn is_attached_short_credential(flag: &str, bytes: &[u8], start: usize) -> bool {
    if start >= bytes.len() || matches!(bytes[start], b'-' | b'\r' | b'\n' | b' ' | b'\t') {
        return false;
    }
    if matches!(bytes[start], b'\'' | b'"')
        || bytes[start..].starts_with(b"$'")
        || bytes[start..].starts_with(b"^\"")
    {
        return true;
    }
    let mut end = start;
    while end < bytes.len() && !matches!(bytes[end], b' ' | b'\t' | b'\r' | b'\n') {
        end += 1;
    }
    let slice = &bytes[start..end];
    match flag {
        "-u" | "-U" => slice.contains(&b':'),
        "-b" => slice.contains(&b'='),
        _ => false,
    }
}

/// 脱敏一个 shell/cmd 词（处理 `$'...'`、`^"..."^`、`'...'`、`"..."` 与无引号词），全部基于字节扫描，UTF-8 安全。
fn redact_shell_word(input: &str, bytes: &[u8], mut cursor: usize, out: &mut String) -> usize {
    if bytes[cursor..].starts_with(b"$'") {
        out.push_str("$'");
        cursor += 2;
        let end = scan_escaped_quote(bytes, cursor, b'\'');
        out.push_str(REDACTED);
        if end < bytes.len() && bytes[end] == b'\'' {
            out.push('\'');
            end + 1
        } else {
            end
        }
    } else if bytes[cursor..].starts_with(b"^\"") {
        out.push_str("^\"");
        cursor += 2;
        let mut end = cursor;
        while end < bytes.len() && !matches!(bytes[end], b'\r' | b'\n') {
            if bytes[end..].starts_with(b"^\"") {
                break;
            }
            end += 1;
        }
        out.push_str(REDACTED);
        if bytes[end..].starts_with(b"^\"") {
            out.push_str("^\"");
            end + 2
        } else {
            end
        }
    } else if matches!(bytes[cursor], b'\'' | b'"') {
        let quote = bytes[cursor];
        out.push(quote as char);
        cursor += 1;
        let end = if quote == b'\'' {
            scan_single_quote(bytes, cursor)
        } else {
            scan_escaped_quote(bytes, cursor, b'"')
        };
        out.push_str(REDACTED);
        if end < bytes.len() && bytes[end] == quote {
            out.push(quote as char);
            end + 1
        } else {
            end
        }
    } else {
        let mut end = cursor;
        while end < bytes.len() && !matches!(bytes[end], b' ' | b'\t' | b'\r' | b'\n') {
            end += 1;
        }
        // `end` 总是落在 ASCII 空白或字符串末尾，必然是合法 UTF-8 边界
        debug_assert!(input.is_char_boundary(end));
        out.push_str(REDACTED);
        end
    }
}

fn scan_single_quote(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && !matches!(bytes[i], b'\'' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

fn scan_escaped_quote(bytes: &[u8], mut i: usize, quote: u8) -> usize {
    while i < bytes.len() && !matches!(bytes[i], b'\r' | b'\n') {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            break;
        }
        i += 1;
    }
    i
}

/// 单遍遮盖所有敏感 HTTP 头（大小写不敏感，零匹配时无拷贝）。
fn redact_all_headers(input: &str) -> Option<String> {
    if !input.contains(':') {
        return None;
    }
    let lower = input.to_ascii_lowercase();
    let lbytes = lower.as_bytes();
    let bytes = input.as_bytes();
    let mut out = String::new();
    let mut cursor = 0;
    let mut i = 0;
    let mut changed = false;

    while i < bytes.len() {
        let boundary = i == 0
            || (!bytes[i - 1].is_ascii_alphanumeric()
                && bytes[i - 1] != b'_'
                && bytes[i - 1] != b'-');
        if boundary
            && matches!(lbytes[i], b'a' | b'p' | b'c' | b's' | b'x')
            && let Some(&header) = SENSITIVE_HEADERS
                .iter()
                .find(|h| lbytes[i..].starts_with(h.as_bytes()))
        {
            let key_end = i + header.len();
            let enclosing_quote =
                (i > 0 && matches!(bytes[i - 1], b'\'' | b'"')).then(|| bytes[i - 1]);
            let value_end = match enclosing_quote {
                Some(b'\'') => scan_single_quote(bytes, key_end),
                Some(b'"') => scan_escaped_quote(bytes, key_end, b'"'),
                _ => input[key_end..]
                    .find(['\r', '\n'])
                    .map_or(input.len(), |offset| key_end + offset),
            };
            if !changed {
                out.reserve(input.len());
                changed = true;
            }
            out.push_str(&input[cursor..key_end]);
            out.push(' ');
            out.push_str(REDACTED);
            cursor = value_end;
            i = value_end;
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        i += ch.len_utf8();
    }
    if !changed {
        return None;
    }
    out.push_str(&input[cursor..]);
    Some(out)
}

/// 单遍遮盖 `Bearer <tok>` / `Basic <b64>` / `OAuth <tok>` / `Digest <...>` 令牌（大小写不敏感，零匹配时无拷贝）。
fn redact_all_auth_schemes(input: &str) -> Option<String> {
    if !input.contains(' ') {
        return None;
    }
    const SCHEMES: &[&[u8]] = &[b"bearer ", b"basic ", b"oauth ", b"digest "];
    let lower = input.to_ascii_lowercase();
    let lbytes = lower.as_bytes();
    let bytes = input.as_bytes();
    let mut out = String::new();
    let mut cursor = 0;
    let mut i = 0;
    let mut changed = false;

    while i < bytes.len() {
        let boundary = i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_');
        if boundary
            && matches!(lbytes[i], b'b' | b'o' | b'd')
            && let Some(&scheme) = SCHEMES.iter().find(|s| lbytes[i..].starts_with(s))
        {
            let mut val_start = i + scheme.len();
            while val_start < bytes.len() && bytes[val_start] == b' ' {
                val_start += 1;
            }
            if !bytes[val_start..].starts_with(REDACTED.as_bytes()) {
                let val_end = input[val_start..]
                    .find([
                        ' ', '\t', '\r', '\n', '"', '\'', ',', ';', ')', ']', '}', '&',
                    ])
                    .map_or(input.len(), |offset| val_start + offset);
                if val_end > val_start {
                    if !changed {
                        out.reserve(input.len());
                        changed = true;
                    }
                    out.push_str(&input[cursor..val_start]);
                    out.push_str(REDACTED);
                    cursor = val_end;
                    i = val_end;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        i += ch.len_utf8();
    }
    if !changed {
        return None;
    }
    out.push_str(&input[cursor..]);
    Some(out)
}

/// 遮盖 JSON（含转义引号 `\"key\":\"val\"`）与 Rust Debug 形式的敏感字段，
/// 如 `"access_token": "abc"`、`\"refresh_token\":\"xyz\"`、`password: "xyz"`、`token: Some("abc")`。
fn redact_structured_fields(input: &str) -> Option<String> {
    if !input.contains(':') {
        return None;
    }
    let bytes = input.as_bytes();
    let mut out = String::new();
    let mut cursor = 0;
    let mut i = 0;
    let mut changed = false;

    while i < bytes.len() {
        // 1. 转义 JSON 引号：`\"key\": \"val\"`
        if bytes[i..].starts_with(b"\\\"")
            && let Some((key_end_bs_quote, key)) = parse_escaped_quoted_ident(input, bytes, i)
            && is_sensitive_key(key)
        {
            let mut p = key_end_bs_quote + 2;
            while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                p += 1;
            }
            if p < bytes.len() && bytes[p] == b':' {
                p += 1;
                while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                    p += 1;
                }
                if let Some((prefix_end, val_end, suffix)) = scan_escaped_structured_value(bytes, p)
                {
                    if !changed {
                        out.reserve(input.len());
                        changed = true;
                    }
                    out.push_str(&input[cursor..prefix_end]);
                    out.push_str(REDACTED);
                    out.push_str(suffix);
                    cursor = val_end;
                    i = val_end;
                    continue;
                }
            }
        }
        // 2. 普通 JSON 引号：`"key": "val"`
        if bytes[i] == b'"'
            && let Some((key_end_quote, key)) = parse_ascii_quoted_ident(input, i)
            && is_sensitive_key(key)
        {
            let mut p = key_end_quote + 1;
            while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                p += 1;
            }
            if p < bytes.len() && bytes[p] == b':' {
                p += 1;
                while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                    p += 1;
                }
                if let Some((prefix_end, val_end, suffix)) = scan_structured_value(bytes, p) {
                    if !changed {
                        out.reserve(input.len());
                        changed = true;
                    }
                    out.push_str(&input[cursor..prefix_end]);
                    out.push_str(REDACTED);
                    out.push_str(suffix);
                    cursor = val_end;
                    i = val_end;
                    continue;
                }
            }
        }
        // 3. Rust Debug 裸键：`key: "val"` / `key: Some("val")`
        if (i == 0
            || (!bytes[i - 1].is_ascii_alphanumeric()
                && bytes[i - 1] != b'_'
                && bytes[i - 1] != b'-'))
            && bytes[i].is_ascii_alphabetic()
        {
            let mut end = i + 1;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
            {
                end += 1;
            }
            let key = &input[i..end];
            if is_sensitive_key(key) && end < bytes.len() && bytes[end] == b':' {
                let mut p = end + 1;
                while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                    p += 1;
                }
                if let Some((prefix_end, val_end, suffix)) = scan_structured_value(bytes, p) {
                    if !changed {
                        out.reserve(input.len());
                        changed = true;
                    }
                    out.push_str(&input[cursor..prefix_end]);
                    out.push_str(REDACTED);
                    out.push_str(suffix);
                    cursor = val_end;
                    i = val_end;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        i += ch.len_utf8();
    }
    if !changed {
        return None;
    }
    out.push_str(&input[cursor..]);
    Some(out)
}

fn parse_ascii_quoted_ident(input: &str, quote_pos: usize) -> Option<(usize, &str)> {
    let bytes = input.as_bytes();
    let mut i = quote_pos + 1;
    let start = i;
    while i < bytes.len() && i - start <= 64 {
        let b = bytes[i];
        if b == b'"' {
            return (i > start).then_some((i, &input[start..i]));
        }
        if !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
            return None;
        }
        i += 1;
    }
    None
}

fn parse_escaped_quoted_ident<'a>(
    input: &'a str,
    bytes: &[u8],
    bs_quote_pos: usize,
) -> Option<(usize, &'a str)> {
    let mut i = bs_quote_pos + 2;
    let start = i;
    while i < bytes.len() && i - start <= 64 {
        if bytes[i..].starts_with(b"\\\"") {
            return (i > start).then_some((i, &input[start..i]));
        }
        let b = bytes[i];
        if !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
            return None;
        }
        i += 1;
    }
    None
}

/// 匹配冒号后的引号字符串（`"..."` 或 `Some("...")`）；只脱敏字符串字面量，不误伤布尔/数字/null。
fn scan_structured_value(bytes: &[u8], p: usize) -> Option<(usize, usize, &'static str)> {
    if bytes[p..].starts_with(b"Some(\"") {
        let content_start = p + 6;
        let end_quote = scan_escaped_quote(bytes, content_start, b'"');
        if end_quote < bytes.len()
            && bytes[end_quote] == b'"'
            && end_quote + 1 < bytes.len()
            && bytes[end_quote + 1] == b')'
        {
            return Some((content_start, end_quote + 2, "\")"));
        }
        return None;
    }
    if p < bytes.len() && bytes[p] == b'"' {
        let content_start = p + 1;
        let end_quote = scan_escaped_quote(bytes, content_start, b'"');
        if end_quote < bytes.len() && bytes[end_quote] == b'"' {
            return Some((content_start, end_quote + 1, "\""));
        }
    }
    None
}

/// 匹配转义 JSON 字符串值：`\"...\"`。
fn scan_escaped_structured_value(bytes: &[u8], p: usize) -> Option<(usize, usize, &'static str)> {
    if !bytes[p..].starts_with(b"\\\"") {
        return None;
    }
    let content_start = p + 2;
    let mut i = content_start;
    while i < bytes.len() && !matches!(bytes[i], b'\r' | b'\n') {
        if bytes[i..].starts_with(b"\\\\") {
            i += 2;
            continue;
        }
        if bytes[i..].starts_with(b"\\\"") {
            return Some((content_start, i + 2, "\\\""));
        }
        i += 1;
    }
    None
}

/// 遮盖 `<key>=<value>` 直到分隔符（大小写不敏感，带键名前边界校验以防误伤 `not_token=keep_me`）。
fn redact_kv_params(input: &str) -> Option<String> {
    if !input.contains('=') {
        return None;
    }
    let bytes = input.as_bytes();
    let mut out = String::new();
    let mut cursor = 0;
    let mut i = 0;
    let mut changed = false;

    while i < bytes.len() {
        let at_boundary = i == 0
            || (!bytes[i - 1].is_ascii_alphanumeric()
                && bytes[i - 1] != b'_'
                && bytes[i - 1] != b'-');
        if at_boundary && bytes[i].is_ascii_alphabetic() {
            let mut end = i + 1;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
            {
                end += 1;
            }
            let key = &input[i..end];
            if end < bytes.len() && bytes[end] == b'=' && is_sensitive_key(key) {
                let val_start = end + 1;
                if !changed {
                    out.reserve(input.len());
                    changed = true;
                }
                out.push_str(&input[cursor..val_start]);
                if val_start < bytes.len() && matches!(bytes[val_start], b'"' | b'\'') {
                    let quote = bytes[val_start];
                    out.push(quote as char);
                    let content_start = val_start + 1;
                    let end_quote = if quote == b'\'' {
                        scan_single_quote(bytes, content_start)
                    } else {
                        scan_escaped_quote(bytes, content_start, b'"')
                    };
                    out.push_str(REDACTED);
                    if end_quote < bytes.len() && bytes[end_quote] == quote {
                        out.push(quote as char);
                        cursor = end_quote + 1;
                        i = cursor;
                    } else {
                        cursor = end_quote;
                        i = cursor;
                    }
                    continue;
                }
                let val_end = scan_param_value_end(bytes, val_start);
                if val_end > val_start {
                    out.push_str(REDACTED);
                }
                cursor = val_end;
                i = val_end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        i += ch.len_utf8();
    }
    if !changed {
        return None;
    }
    out.push_str(&input[cursor..]);
    Some(out)
}

fn scan_param_value_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() {
        if matches!(
            bytes[i],
            b'&' | b';'
                | b' '
                | b'\t'
                | b'\r'
                | b'\n'
                | b'"'
                | b'\''
                | b','
                | b')'
                | b']'
                | b'}'
                | b'#'
                | b'>'
        ) {
            break;
        }
        // JSON 转义的 `\u0026`（&），字节切片比较避免非 ASCII 字符边界问题
        if bytes[i] == b'\\' && bytes[i..].starts_with(b"\\u0026") {
            break;
        }
        i += 1;
    }
    i
}

/// 遮盖百分号编码嵌套链接里的 `<key>%3D<value>`（大小写不敏感，纯字节扫描 UTF-8 安全）。
fn redact_encoded_params(input: &str) -> Option<String> {
    if !input.contains('%') {
        return None;
    }
    let lower = input.to_ascii_lowercase();
    if !lower.contains("%3d") {
        return None;
    }
    let bytes = input.as_bytes();
    let lbytes = lower.as_bytes();
    let mut out = String::new();
    let mut cursor = 0;
    let mut i = 0;
    let mut changed = false;

    while i < bytes.len() {
        let preceded_by_encoded_sep = i >= 3
            && matches!(
                &lbytes[i - 3..i],
                b"%3f" | b"%26" | b"%23" | b"%2f" | b"%3b" | b"%20" | b"%2c" | b"%22" | b"%27"
            );
        let at_boundary = i == 0
            || preceded_by_encoded_sep
            || (!bytes[i - 1].is_ascii_alphanumeric()
                && bytes[i - 1] != b'_'
                && bytes[i - 1] != b'-');
        if at_boundary && bytes[i].is_ascii_alphabetic() {
            let mut end = i + 1;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
            {
                end += 1;
            }
            let key = &input[i..end];
            if lbytes[end..].starts_with(b"%3d") && is_sensitive_key(key) {
                let val_start = end + 3;
                let mut val_end = val_start;
                while val_end < bytes.len() {
                    if lbytes[val_end..].starts_with(b"%26")
                        || lbytes[val_end..].starts_with(b"%23")
                        || matches!(
                            bytes[val_end],
                            b'&' | b';'
                                | b' '
                                | b'\t'
                                | b'\r'
                                | b'\n'
                                | b'"'
                                | b'\''
                                | b','
                                | b')'
                                | b']'
                                | b'}'
                                | b'#'
                        )
                    {
                        break;
                    }
                    val_end += 1;
                }
                if !changed {
                    out.reserve(input.len());
                    changed = true;
                }
                out.push_str(&input[cursor..val_start]);
                if val_end > val_start {
                    out.push_str(REDACTED);
                }
                cursor = val_end;
                i = val_end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        i += ch.len_utf8();
    }
    if !changed {
        return None;
    }
    out.push_str(&input[cursor..]);
    Some(out)
}

/// 遮盖形如 `eyJ<hdr>.<payload>.<sig>` 的 JWT。
fn redact_jwt_tokens(input: &str) -> Option<String> {
    if !input.contains("eyJ") {
        return None;
    }
    let bytes = input.as_bytes();
    let mut out = String::new();
    let mut cursor = 0;
    let mut scan = 0;
    let mut changed = false;
    while let Some(rel) = input[scan..].find("eyJ") {
        let start = scan + rel;
        let boundary = start == 0 || !is_jwt_char(bytes[start - 1]);
        if !boundary {
            scan = start + 3;
            continue;
        }
        if let Some(end) = match_jwt(bytes, start) {
            if !changed {
                out.reserve(input.len());
                changed = true;
            }
            out.push_str(&input[cursor..start]);
            out.push_str(REDACTED);
            cursor = end;
            scan = end;
        } else {
            scan = start + 3;
        }
    }
    if !changed {
        return None;
    }
    out.push_str(&input[cursor..]);
    Some(out)
}

fn is_jwt_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn match_jwt(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    while i < bytes.len() && is_jwt_char(bytes[i]) {
        i += 1;
    }
    if i - start < 8 || i >= bytes.len() || bytes[i] != b'.' {
        return None;
    }
    i += 1;
    let p2 = i;
    while i < bytes.len() && is_jwt_char(bytes[i]) {
        i += 1;
    }
    if i - p2 < 8 || i >= bytes.len() || bytes[i] != b'.' {
        return None;
    }
    i += 1;
    let p3 = i;
    while i < bytes.len() && is_jwt_char(bytes[i]) {
        i += 1;
    }
    (i - p3 >= 6).then_some(i)
}

/// 遮盖具有固定高置信度前缀的 API 令牌（GitHub PAT、OpenAI/Anthropic `sk-`、Slack `xox*`、Google `AIza`）。
fn redact_prefixed_tokens(input: &str) -> Option<String> {
    const PREFIXES: &[(&str, usize)] = &[
        ("github_pat_", 16),
        ("ghp_", 16),
        ("gho_", 16),
        ("ghu_", 16),
        ("ghs_", 16),
        ("ghr_", 16),
        ("xoxb-", 12),
        ("xoxp-", 12),
        ("xoxa-", 12),
        ("AIza", 16),
        ("sk-", 16),
    ];
    let mut current: Option<String> = None;
    for &(prefix, min_rest) in PREFIXES {
        let src = current.as_deref().unwrap_or(input);
        if !src.contains(prefix) {
            continue;
        }
        let bytes = src.as_bytes();
        let mut out = String::new();
        let mut cursor = 0;
        let mut scan = 0;
        let mut changed = false;
        while let Some(rel) = src[scan..].find(prefix) {
            let start = scan + rel;
            let boundary = start == 0
                || (!bytes[start - 1].is_ascii_alphanumeric() && bytes[start - 1] != b'_');
            if !boundary {
                scan = start + prefix.len();
                continue;
            }
            let mut end = start + prefix.len();
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
            {
                end += 1;
            }
            if end - (start + prefix.len()) >= min_rest {
                if !changed {
                    out.reserve(src.len());
                    changed = true;
                }
                out.push_str(&src[cursor..start]);
                out.push_str(REDACTED);
                cursor = end;
                scan = end;
            } else {
                scan = start + prefix.len();
            }
        }
        if changed {
            out.push_str(&src[cursor..]);
            current = Some(out);
        }
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_redaction_strips_userinfo_and_sensitive_params_while_keeping_safe_params() {
        let raw = Url::parse(
            "https://alice:hunter2@cdn.example.com:8443/v/1.m3u8?id=42&X-Amz-Signature=deadbeef&X-Amz-Credential=AKIA123&hdnts=exp=1~hmac=xyz&Policy=abc&Key-Pair-Id=K123&token=tok1&access-token=htok2&lang=zh#access_token=frag_tok",
        )
        .unwrap();
        let safe = redact_url(&raw);
        assert!(safe.starts_with("https://<redacted>@cdn.example.com:8443/v/1.m3u8?"));
        assert!(safe.contains("id=42"), "{safe}");
        assert!(safe.contains("lang=zh"), "{safe}");
        for leaked in [
            "alice", "hunter2", "deadbeef", "AKIA123", "hmac=xyz", "abc", "K123", "tok1", "htok2",
            "frag_tok",
        ] {
            assert!(!safe.contains(leaked), "leaked {leaked} in {safe}");
        }
    }

    #[test]
    fn magnet_url_redacts_private_tracker_passkey_and_web_seed_credentials() {
        let magnet = Url::parse(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=demo&tr=https%3A%2F%2Ftracker.example%2Fannounce%3Fpasskey%3Dpt_secret_999%26port%3D80&ws=https%3A%2F%2Falice%3Ahunter2%40cdn.example%2Fa.bin",
        )
        .unwrap();
        let safe = redact_url(&magnet);
        assert!(safe.contains("0123456789abcdef0123456789abcdef01234567"));
        assert!(!safe.contains("pt_secret_999"), "{safe}");
        assert!(!safe.contains("alice"), "{safe}");
        assert!(!safe.contains("hunter2"), "{safe}");
    }

    #[test]
    fn text_redaction_covers_headers_curl_jwt_json_escaped_json_and_attached_short_flags() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyMTIzNCJ9.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let raw = format!(
            "curl -ualice:hunter2 -bsid=attached_ck 'https://u:p@api.example/x?sig=s1&token=t1&p={jwt}' -u 'bob:pass99' -b 'sid=ck1; a=2' -H 'Authorization: Bearer tok_bearer_1' -H 'Proxy-Authorization: Basic dXNlcjpwYXNz'\n\
             Set-Cookie: session=sess_secret; HttpOnly\n\
             {{\"access_token\": \"pikpak_at\", \"refresh_token\": \"pikpak_rt\", \"captcha_token\": \"pikpak_ct\", \"account_id\": \"acct_raw_1\", \"X-Captcha-Token\": \"CAP_HDR_1\", \"X-Solen-Token\": \"SOL_HDR_2\", \"Set-Cookie\": \"c_user=SC_HDR_3\", \"Proxy-Authorization\": \"Token PX_HDR_4\"}}\n\
             body=\"{{\\\"access_token\\\":\\\"ESC_AT_1\\\",\\\"refresh_token\\\":\\\"ESC_RT_2\\\",\\\"password\\\":\\\"ESC_PW_3\\\"}}\"\n\
             pat=ghp_1234567890abcdef1234567890abcdef not_token=keep_me"
        );
        let safe = redact_text(&raw);
        for leaked in [
            "alice:hunter2",
            "attached_ck",
            "u:p@",
            "s1",
            "t1",
            "bob:pass99",
            "sid=ck1",
            "tok_bearer_1",
            "dXNlcjpwYXNz",
            "sess_secret",
            "pikpak_at",
            "pikpak_rt",
            "pikpak_ct",
            "acct_raw_1",
            "CAP_HDR_1",
            "SOL_HDR_2",
            "SC_HDR_3",
            "PX_HDR_4",
            "ESC_AT_1",
            "ESC_RT_2",
            "ESC_PW_3",
            "eyJhbGciOiJIUzI1NiJ9",
            "ghp_1234567890abcdef1234567890abcdef",
        ] {
            assert!(!safe.contains(leaked), "leaked {leaked} in {safe}");
        }
        assert!(safe.contains("not_token=keep_me"), "{safe}");
    }

    #[test]
    fn non_ascii_utf8_in_cmd_quotes_and_encoded_params_never_panics() {
        let s1 = redact_text("-u ^\"中文密码^\" https://example.com");
        assert!(!s1.contains("中文密码"), "{s1}");
        let s2 = redact_text(
            "https://example.com/?next=https%3A%2F%2Fa.b%2F%3Ftoken%3D中文令牌%26ok%3D1",
        );
        assert!(!s2.contains("中文令牌"), "{s2}");
        let s3 = redact_text("https%3A%2F%2F用户%3A口令%40cdn.example%2Ffile");
        assert!(!s3.contains("口令"), "{s3}");
    }

    #[test]
    fn path_and_text_home_redaction_replaces_home_prefix() {
        let home = Path::new("/Users/alice");
        assert_eq!(
            redact_path(Path::new("/Users/alice/Downloads/a.mp4"), Some(home)),
            "~/Downloads/a.mp4"
        );
        assert_eq!(redact_path(home, Some(home)), "~");
        let text = redact_text_with_home("panic at /Users/alice/work/file.rs", Some(home));
        assert_eq!(text, "panic at ~/work/file.rs");
        let file_url = Url::parse("file:///Users/alice/Downloads/a.torrent").unwrap();
        assert_eq!(
            redact_url_with_home(&file_url, Some(home)),
            "file://~/Downloads/a.torrent"
        );
        // 相对路径连续 `..` 不会相互抵消而误命中前缀，Unix 含冒号目录名可被 `..` 正常弹出
        assert!(
            strip_prefix_platform(Path::new("../../Users/alice/a"), Path::new("Users/alice"))
                .is_none()
        );
        assert_eq!(
            strip_prefix_platform(Path::new("/tmp/a:/../data/file"), Path::new("/tmp/data")),
            Some(PathBuf::from("file"))
        );
    }
}
