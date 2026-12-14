//! 统一敏感信息脱敏：供诊断包导出与崩溃日志共用。
//!
//! 覆盖以下敏感向量：
//! - URL 中的 `userinfo`（`scheme://user:pass@host`）与预签名 / 认证查询参数（`token`、`sig`、`signature`、
//!   `X-Amz-*`、`key`、`auth`、`password`、`secret`、`access_token`、`hdnts`、`Policy`、`Key-Pair-Id`、
//!   `passkey`、`authkey` 等，含 fragment 与百分号编码片段及磁力链接内的私有 tracker 地址）；
//! - HTTP 头（`Authorization`、`Proxy-Authorization`、`Cookie`、`Set-Cookie`、`X-Api-Key`、`X-Auth-Token`、
//!   `X-Captcha-Token` 等）与 cURL 凭据参数（`-u` / `--user` / `-U` / `--proxy-user` / `-b` / `--cookie` /
//!   `--oauth2-bearer`）；
//! - Bearer / Basic / OAuth / Digest 认证令牌、JWT 以及常见平台 API 令牌；
//! - JSON / KV / Rust Debug 输出中的敏感字段（含 PikPak 凭据、控制协议令牌、账号标识与联系方式）。

use std::path::Path;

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

/// 需要脱敏的 URL 查询参数名与 KV 键名（全小写精确匹配）。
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
    "sub_token",
    "sig",
    "signature",
    "sign",
    "key",
    "api_key",
    "apikey",
    "api_hash",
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
    "key-pair-id",
    "key_pair_id",
    "q-signature",
    "q-ak",
    "q-sign-time",
    "q-key-time",
    "q-url-param-list",
    "q-header-list",
    "ossaccesskeyid",
    "googleaccessid",
    "awsaccesskeyid",
    "security-token",
    "security_token",
    "device_id",
    "account_id",
    "pikpak_user",
    "user_id",
    "username",
    "phone",
    "email",
    "handle",
];

/// 需要脱敏的参数/键名前缀（全小写）。
const SENSITIVE_KEY_PREFIXES: &[&str] = &[
    "x-amz-",
    "x_amz_",
    "x-goog-",
    "x_goog_",
    "x-oss-",
    "x_oss_",
    "x-cos-",
    "x_cos_",
    "x-qiniu-",
    "x-ms-",
    "x-auth-",
    "x-api-",
    "x-session-",
    "x-csrf-",
];

/// 判断参数名或字段名（大小写不敏感）是否属于敏感键。
pub fn is_sensitive_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    if SENSITIVE_QUERY_KEYS.contains(&lower.as_str()) {
        return true;
    }
    SENSITIVE_KEY_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

/// 对解析成功的 [`Url`] 做彻底脱敏：
/// - 剥离 `username` / `password`（替换为 `<redacted>@`）；
/// - 脱敏查询参数与 fragment 中的敏感键值对；
/// - 对 `magnet:` 链接中的 `tr`（tracker URL）递归脱敏，防止私有 PT tracker 泄露 `passkey` 等凭据。
pub fn redact_url(url: &Url) -> String {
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
    out.push_str(url.path());
    if let Some(query) = url.query() {
        out.push('?');
        out.push_str(&redact_query_string(query, url.scheme() == "magnet"));
    }
    if let Some(fragment) = url.fragment() {
        out.push('#');
        out.push_str(&redact_query_string(fragment, false));
    }
    out
}

/// 脱敏路径字符串：将当前用户主目录前缀替换为 `~`，并对其余片段应用文本脱敏。
pub fn redact_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home
        && let Ok(rel) = path.strip_prefix(home)
    {
        if rel.as_os_str().is_empty() {
            return "~".to_owned();
        }
        return format!("~/{}", redact_text(&rel.to_string_lossy()));
    }
    redact_text(&path.to_string_lossy())
}

/// 对任意文本（日志、错误消息、崩溃报告、配置字符串等）执行全向量脱敏。
pub fn redact_text(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut out = redact_url_userinfo(input);
    out = redact_curl_flags(&out);
    for header in SENSITIVE_HEADERS {
        out = redact_header_value(&out, header);
    }
    out = redact_auth_schemes(&out);
    out = redact_structured_fields(&out);
    out = redact_kv_params(&out);
    out = redact_encoded_params(&out);
    out = redact_jwt_tokens(&out);
    out = redact_prefixed_tokens(&out);
    out
}

fn redact_query_string(query: &str, is_magnet: bool) -> String {
    let mut out = String::with_capacity(query.len());
    for (idx, part) in query.split('&').enumerate() {
        if idx > 0 {
            out.push('&');
        }
        let Some((key, val)) = part.split_once('=') else {
            out.push_str(part);
            continue;
        };
        if is_magnet && key.eq_ignore_ascii_case("tr") {
            let decoded = percent_encoding::percent_decode_str(val).decode_utf8_lossy();
            let safe = if let Ok(tracker_url) = Url::parse(&decoded) {
                redact_url(&tracker_url)
            } else {
                redact_text(&decoded)
            };
            out.push_str(key);
            out.push('=');
            out.push_str(&safe);
        } else if is_sensitive_key(key) {
            out.push_str(key);
            out.push('=');
            out.push_str(REDACTED);
        } else {
            // 值内部可能嵌入带凭据的 URL 或编码参数
            out.push_str(key);
            out.push('=');
            if val.contains("://") || val.contains("%3D") || val.contains("%3d") {
                out.push_str(&redact_text(val));
            } else {
                out.push_str(val);
            }
        }
    }
    out
}

/// 遮盖任意 `scheme://user:pass@host` 中的 userinfo。
fn redact_url_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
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
        } else {
            out.push_str(authority);
        }
        rest = &rest[authority_end..];
    }
    out.push_str(rest);
    out
}

/// 遮盖 cURL 命令行片段中的凭据参数值：`-u`/`--user`/`-U`/`--proxy-user`/`-b`/`--cookie`/`--oauth2-bearer`。
fn redact_curl_flags(input: &str) -> String {
    let flags = [
        "--oauth2-bearer",
        "--proxy-user",
        "--cookie",
        "--user",
        "-u",
        "-U",
        "-b",
    ];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while cursor < bytes.len() {
        let mut matched_flag: Option<&str> = None;
        let at_boundary = cursor == 0
            || matches!(
                bytes[cursor - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b'(' | b'[' | b';'
            );
        if at_boundary {
            for &flag in &flags {
                if input[cursor..].starts_with(flag) {
                    let after = cursor + flag.len();
                    if after < bytes.len() && matches!(bytes[after], b' ' | b'\t' | b'=') {
                        matched_flag = Some(flag);
                        break;
                    }
                }
            }
        }
        let Some(flag) = matched_flag else {
            let ch = input[cursor..].chars().next().unwrap_or('\0');
            out.push(ch);
            cursor += ch.len_utf8();
            continue;
        };
        let after_flag = cursor + flag.len();
        out.push_str(&input[cursor..after_flag]);
        cursor = after_flag;
        // 复制 `=` 或空白分隔符
        if cursor < bytes.len() && bytes[cursor] == b'=' {
            out.push('=');
            cursor += 1;
        } else {
            while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
                out.push(bytes[cursor] as char);
                cursor += 1;
            }
        }
        if cursor >= bytes.len() || matches!(bytes[cursor], b'\r' | b'\n') {
            continue;
        }
        // 识别引号包裹值（'...' / "..." / ^"..."^ / $'...'）或无引号词
        if input[cursor..].starts_with("$'") {
            out.push_str("$'");
            cursor += 2;
            let end = scan_escaped_quote(bytes, cursor, b'\'');
            out.push_str(REDACTED);
            if end < bytes.len() && bytes[end] == b'\'' {
                out.push('\'');
                cursor = end + 1;
            } else {
                cursor = end;
            }
        } else if input[cursor..].starts_with("^\"") {
            out.push_str("^\"");
            cursor += 2;
            let mut end = cursor;
            while end < bytes.len() && !matches!(bytes[end], b'\r' | b'\n') {
                if input[end..].starts_with("^\"") {
                    break;
                }
                end += 1;
            }
            out.push_str(REDACTED);
            if input[end..].starts_with("^\"") {
                out.push_str("^\"");
                cursor = end + 2;
            } else {
                cursor = end;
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
                cursor = end + 1;
            } else {
                cursor = end;
            }
        } else {
            let mut end = cursor;
            while end < bytes.len() && !matches!(bytes[end], b' ' | b'\t' | b'\r' | b'\n') {
                end += 1;
            }
            out.push_str(REDACTED);
            cursor = end;
        }
    }
    out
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

/// 遮盖 `<header>: <value>`（大小写不敏感）。若头处于单引号/双引号内部，在闭合引号处停止以保留外部结构，否则脱敏到行尾。
fn redact_header_value(input: &str, needle_lower: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find(needle_lower) {
        let start = cursor + rel;
        let boundary = start == 0
            || (!bytes[start - 1].is_ascii_alphanumeric()
                && bytes[start - 1] != b'_'
                && bytes[start - 1] != b'-');
        let key_end = start + needle_lower.len();
        if !boundary {
            out.push_str(&input[cursor..key_end]);
            cursor = key_end;
            continue;
        }
        let enclosing_quote =
            (start > 0 && matches!(bytes[start - 1], b'\'' | b'"')).then(|| bytes[start - 1]);
        out.push_str(&input[cursor..key_end]);
        let value_end = match enclosing_quote {
            Some(b'\'') => scan_single_quote(bytes, key_end),
            Some(b'"') => scan_escaped_quote(bytes, key_end, b'"'),
            _ => input[key_end..]
                .find(['\r', '\n'])
                .map_or(input.len(), |offset| key_end + offset),
        };
        out.push(' ');
        out.push_str(REDACTED);
        cursor = value_end;
    }
    out.push_str(&input[cursor..]);
    out
}

/// 遮盖 `Bearer <tok>` / `Basic <b64>` / `OAuth <tok>` / `Digest <...>` 令牌（大小写不敏感）。
fn redact_auth_schemes(input: &str) -> String {
    let schemes = ["bearer ", "basic ", "oauth ", "digest "];
    let mut current = input.to_owned();
    for scheme in schemes {
        let lower = current.to_ascii_lowercase();
        let bytes = current.as_bytes();
        let mut out = String::with_capacity(current.len());
        let mut cursor = 0;
        while let Some(rel) = lower[cursor..].find(scheme) {
            let start = cursor + rel;
            let boundary = start == 0
                || (!bytes[start - 1].is_ascii_alphanumeric() && bytes[start - 1] != b'_');
            let after_scheme = start + scheme.len();
            if !boundary {
                out.push_str(&current[cursor..after_scheme]);
                cursor = after_scheme;
                continue;
            }
            out.push_str(&current[cursor..after_scheme]);
            let mut val_start = after_scheme;
            while val_start < bytes.len() && bytes[val_start] == b' ' {
                out.push(' ');
                val_start += 1;
            }
            if current[val_start..].starts_with(REDACTED) {
                cursor = val_start;
                continue;
            }
            let val_end = current[val_start..]
                .find([
                    ' ', '\t', '\r', '\n', '"', '\'', ',', ';', ')', ']', '}', '&',
                ])
                .map_or(current.len(), |offset| val_start + offset);
            if val_end > val_start {
                out.push_str(REDACTED);
                cursor = val_end;
            } else {
                cursor = val_start;
            }
        }
        out.push_str(&current[cursor..]);
        current = out;
    }
    current
}

/// 遮盖 JSON 与 Rust Debug 形式的敏感字段，如 `"access_token": "abc"`、`password: "xyz"`、`token: Some("abc")`。
fn redact_structured_fields(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        // 识别 `"key":` 或 `key:`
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
                if let Some((prefix_end, val_end, suffix)) = scan_structured_value(input, p) {
                    out.push_str(&input[i..prefix_end]);
                    out.push_str(REDACTED);
                    out.push_str(suffix);
                    i = val_end;
                    continue;
                }
            }
        } else if (i == 0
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
                if let Some((prefix_end, val_end, suffix)) = scan_structured_value(input, p) {
                    out.push_str(&input[i..prefix_end]);
                    out.push_str(REDACTED);
                    out.push_str(suffix);
                    i = val_end;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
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

/// 匹配冒号后的引号字符串（`"..."` 或 `Some("...")`）；只脱敏字符串字面量，不误伤布尔/数字/null。
fn scan_structured_value(input: &str, p: usize) -> Option<(usize, usize, &'static str)> {
    let bytes = input.as_bytes();
    if input[p..].starts_with("Some(\"") {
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

/// 遮盖 `<key>=<value>` 直到分隔符（大小写不敏感，带键名前边界校验以防误伤 `not_token=keep_me`）。
fn redact_kv_params(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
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
                out.push_str(&input[i..val_start]);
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
                        i = end_quote + 1;
                    } else {
                        i = end_quote;
                    }
                    continue;
                }
                let val_end = scan_param_value_end(input, val_start);
                if val_end > val_start {
                    out.push_str(REDACTED);
                }
                i = val_end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scan_param_value_end(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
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
        // JSON 转义的 `\u0026`（&）
        if bytes[i] == b'\\' && input[i..].starts_with("\\u0026") {
            break;
        }
        i += 1;
    }
    i
}

/// 遮盖百分号编码嵌套链接里的 `<key>%3D<value>`（大小写不敏感）。
fn redact_encoded_params(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    if !lower.contains("%3d") {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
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
            if lower[end..].starts_with("%3d") && is_sensitive_key(key) {
                let val_start = end + 3;
                out.push_str(&input[i..val_start]);
                let mut val_end = val_start;
                while val_end < bytes.len() {
                    if lower[val_end..].starts_with("%26")
                        || lower[val_end..].starts_with("%23")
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
                if val_end > val_start {
                    out.push_str(REDACTED);
                }
                i = val_end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 遮盖形如 `eyJ<hdr>.<payload>.<sig>` 的 JWT。
fn redact_jwt_tokens(input: &str) -> String {
    if !input.contains("eyJ") {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = input[cursor..].find("eyJ") {
        let start = cursor + rel;
        let boundary = start == 0 || !is_jwt_char(bytes[start - 1]);
        if !boundary {
            out.push_str(&input[cursor..start + 3]);
            cursor = start + 3;
            continue;
        }
        if let Some(end) = match_jwt(bytes, start) {
            out.push_str(&input[cursor..start]);
            out.push_str(REDACTED);
            cursor = end;
        } else {
            out.push_str(&input[cursor..start + 3]);
            cursor = start + 3;
        }
    }
    out.push_str(&input[cursor..]);
    out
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
fn redact_prefixed_tokens(input: &str) -> String {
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
    let mut current = input.to_owned();
    for &(prefix, min_rest) in PREFIXES {
        if !current.contains(prefix) {
            continue;
        }
        let bytes = current.as_bytes();
        let mut out = String::with_capacity(current.len());
        let mut cursor = 0;
        while let Some(rel) = current[cursor..].find(prefix) {
            let start = cursor + rel;
            let boundary = start == 0
                || (!bytes[start - 1].is_ascii_alphanumeric() && bytes[start - 1] != b'_');
            if !boundary {
                out.push_str(&current[cursor..start + prefix.len()]);
                cursor = start + prefix.len();
                continue;
            }
            let mut end = start + prefix.len();
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
            {
                end += 1;
            }
            if end - (start + prefix.len()) >= min_rest {
                out.push_str(&current[cursor..start]);
                out.push_str(REDACTED);
                cursor = end;
            } else {
                out.push_str(&current[cursor..start + prefix.len()]);
                cursor = start + prefix.len();
            }
        }
        out.push_str(&current[cursor..]);
        current = out;
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_redaction_strips_userinfo_and_sensitive_params_while_keeping_safe_params() {
        let raw = Url::parse(
            "https://alice:hunter2@cdn.example.com:8443/v/1.m3u8?id=42&X-Amz-Signature=deadbeef&X-Amz-Credential=AKIA123&hdnts=exp=1~hmac=xyz&Policy=abc&Key-Pair-Id=K123&token=tok1&lang=zh#access_token=frag_tok",
        )
        .unwrap();
        let safe = redact_url(&raw);
        assert!(safe.starts_with("https://<redacted>@cdn.example.com:8443/v/1.m3u8?"));
        assert!(safe.contains("id=42"), "{safe}");
        assert!(safe.contains("lang=zh"), "{safe}");
        for leaked in [
            "alice", "hunter2", "deadbeef", "AKIA123", "hmac=xyz", "abc", "K123", "tok1",
            "frag_tok",
        ] {
            assert!(!safe.contains(leaked), "leaked {leaked} in {safe}");
        }
    }

    #[test]
    fn magnet_url_redacts_private_tracker_passkey() {
        let magnet = Url::parse(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=demo&tr=https%3A%2F%2Ftracker.example%2Fannounce%3Fpasskey%3Dpt_secret_999%26port%3D80",
        )
        .unwrap();
        let safe = redact_url(&magnet);
        assert!(safe.contains("0123456789abcdef0123456789abcdef01234567"));
        assert!(!safe.contains("pt_secret_999"), "{safe}");
    }

    #[test]
    fn text_redaction_covers_headers_curl_jwt_json_and_preserves_safe_keys() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyMTIzNCJ9.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let raw = format!(
            "curl 'https://u:p@api.example/x?sig=s1&token=t1' -u 'bob:pass99' -b 'sid=ck1; a=2' -H 'Authorization: Bearer tok_bearer_1' -H 'Proxy-Authorization: Basic dXNlcjpwYXNz'\n\
             Set-Cookie: session=sess_secret; HttpOnly\n\
             {{\"access_token\": \"pikpak_at\", \"refresh_token\": \"pikpak_rt\", \"captcha_token\": \"pikpak_ct\", \"account_id\": \"acct_raw_1\"}}\n\
             jwt={jwt} pat=ghp_1234567890abcdef1234567890abcdef not_token=keep_me"
        );
        let safe = redact_text(&raw);
        for leaked in [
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
            "eyJhbGciOiJIUzI1NiJ9",
            "ghp_1234567890abcdef1234567890abcdef",
        ] {
            assert!(!safe.contains(leaked), "leaked {leaked} in {safe}");
        }
        assert!(safe.contains("not_token=keep_me"), "{safe}");
    }

    #[test]
    fn path_redaction_replaces_home_prefix() {
        let home = Path::new("/Users/alice");
        assert_eq!(
            redact_path(Path::new("/Users/alice/Downloads/a.mp4"), Some(home)),
            "~/Downloads/a.mp4"
        );
        assert_eq!(redact_path(home, Some(home)), "~");
    }
}
