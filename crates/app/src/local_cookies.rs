//! 从本机已安装浏览器（Chrome / Arc / Edge / Brave / Chromium / Firefox / Safari）受控只读读取匹配指定主机模式的站点 Cookie。
//!
//! 安全不变量：
//! - 全程只读复制到临时目录后读取，绝不锁住或修改浏览器原数据库，结束后立即清理临时文件；
//! - 严格按插件声明的 [`solen_plugin::HostPattern`] 过滤，绝不读取或返回无关站点 Cookie；
//! - 返回的 Cookie 仅驻留调用方纯内存会话，绝不写入应用数据库或日志；
//! - 纯安全 Rust 实现（`unsafe_code = "forbid"`），无外部额外加密库依赖。

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};
use solen_plugin::{Cookie, HostPattern};

use crate::Error;

/// 本机已探测浏览器类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalBrowserKind {
    Chrome,
    Arc,
    Edge,
    Brave,
    Chromium,
    Safari,
    Firefox,
}

impl LocalBrowserKind {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn code(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Arc => "arc",
            Self::Edge => "edge",
            Self::Brave => "brave",
            Self::Chromium => "chromium",
            Self::Safari => "safari",
            Self::Firefox => "firefox",
        }
    }

    fn display_name(self) -> &'static str {
        match self {
            Self::Chrome => "Chrome",
            Self::Arc => "Arc",
            Self::Edge => "Edge",
            Self::Brave => "Brave",
            Self::Chromium => "Chromium",
            Self::Safari => "Safari",
            Self::Firefox => "Firefox",
        }
    }

    #[cfg(target_os = "macos")]
    fn keychain_service(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Chrome => Some(("Chrome Safe Storage", "Chrome")),
            Self::Arc => Some(("Arc Safe Storage", "Arc")),
            Self::Edge => Some(("Microsoft Edge Safe Storage", "Microsoft Edge")),
            Self::Brave => Some(("Brave Safe Storage", "Brave")),
            Self::Chromium => Some(("Chromium Safe Storage", "Chromium")),
            Self::Safari | Self::Firefox => None,
        }
    }
}

/// 一条可从本机读取登录 Cookie 的浏览器资料项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalBrowserProfile {
    /// 稳定标识（如 `chrome:Default`、`safari:default`、`firefox:abc.default-release`）。
    pub id: String,
    /// 面向用户的展示名称（如 `Chrome`、`Chrome · Profile 1`、`Safari`）。
    pub label: String,
    pub kind: LocalBrowserKind,
    pub(crate) cookie_path: PathBuf,
}

/// 探测本机已安装且存在 Cookie 文件的浏览器资料列表。
pub fn discover_local_browsers() -> Vec<LocalBrowserProfile> {
    let Some(home) = user_home_dir() else {
        return Vec::new();
    };
    discover_local_browsers_in(&home)
}

fn user_home_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

fn discover_local_browsers_in(home: &Path) -> Vec<LocalBrowserProfile> {
    let mut out = Vec::new();

    #[cfg(target_os = "macos")]
    {
        let app_support = home.join("Library/Application Support");
        let chromium_roots = [
            (LocalBrowserKind::Chrome, app_support.join("Google/Chrome")),
            (LocalBrowserKind::Arc, app_support.join("Arc/User Data")),
            (LocalBrowserKind::Edge, app_support.join("Microsoft Edge")),
            (
                LocalBrowserKind::Brave,
                app_support.join("BraveSoftware/Brave-Browser"),
            ),
            (LocalBrowserKind::Chromium, app_support.join("Chromium")),
        ];
        for (kind, root) in chromium_roots {
            collect_chromium_profiles(kind, &root, &mut out);
        }
        let safari_candidates = [
            home.join(
                "Library/Containers/com.apple.Safari/Data/Library/Cookies/Cookies.binarycookies",
            ),
            home.join("Library/Cookies/Cookies.binarycookies"),
        ];
        for path in safari_candidates {
            if path.is_file() {
                out.push(LocalBrowserProfile {
                    id: "safari:default".to_owned(),
                    label: "Safari".to_owned(),
                    kind: LocalBrowserKind::Safari,
                    cookie_path: path,
                });
                break;
            }
        }
        collect_firefox_profiles(&app_support.join("Firefox/Profiles"), &mut out);
    }

    #[cfg(target_os = "linux")]
    {
        let config_dir = home.join(".config");
        let chromium_roots = [
            (LocalBrowserKind::Chrome, config_dir.join("google-chrome")),
            (LocalBrowserKind::Chromium, config_dir.join("chromium")),
            (LocalBrowserKind::Edge, config_dir.join("microsoft-edge")),
            (
                LocalBrowserKind::Brave,
                config_dir.join("BraveSoftware/Brave-Browser"),
            ),
        ];
        for (kind, root) in chromium_roots {
            collect_chromium_profiles(kind, &root, &mut out);
        }
        collect_firefox_profiles(&home.join(".mozilla/firefox"), &mut out);
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            collect_firefox_profiles(
                &PathBuf::from(appdata).join("Mozilla/Firefox/Profiles"),
                &mut out,
            );
        }
        let _ = home;
    }

    out
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn collect_chromium_profiles(
    kind: LocalBrowserKind,
    root: &Path,
    out: &mut Vec<LocalBrowserProfile>,
) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut profile_dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name != "Default" && !name.starts_with("Profile ") {
            continue;
        }
        let cookie_path = path.join("Cookies");
        let network_cookie_path = path.join("Network/Cookies");
        let chosen = if cookie_path.is_file() {
            cookie_path
        } else if network_cookie_path.is_file() {
            network_cookie_path
        } else {
            continue;
        };
        profile_dirs.push((name, chosen));
    }
    profile_dirs.sort_by(|a, b| {
        let a_default = a.0 == "Default";
        let b_default = b.0 == "Default";
        b_default.cmp(&a_default).then_with(|| a.0.cmp(&b.0))
    });
    let multi = profile_dirs.len() > 1;
    for (prof_name, cookie_path) in profile_dirs {
        let label = if multi || prof_name != "Default" {
            format!("{} · {prof_name}", kind.display_name())
        } else {
            kind.display_name().to_owned()
        };
        out.push(LocalBrowserProfile {
            id: format!("{}:{prof_name}", kind.code()),
            label,
            kind,
            cookie_path,
        });
    }
}

fn collect_firefox_profiles(root: &Path, out: &mut Vec<LocalBrowserProfile>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let cookie_path = path.join("cookies.sqlite");
        if !cookie_path.is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str().map(str::to_owned) {
            found.push((name, cookie_path));
        }
    }
    found.sort_by(|a, b| {
        let a_rel = a.0.contains("default-release");
        let b_rel = b.0.contains("default-release");
        b_rel.cmp(&a_rel).then_with(|| a.0.cmp(&b.0))
    });
    let multi = found.len() > 1;
    for (name, cookie_path) in found {
        let short = name.split_once('.').map_or(name.as_str(), |(_, tail)| tail);
        let label = if multi {
            format!("Firefox · {short}")
        } else {
            "Firefox".to_owned()
        };
        out.push(LocalBrowserProfile {
            id: format!("firefox:{name}"),
            label,
            kind: LocalBrowserKind::Firefox,
            cookie_path,
        });
    }
}

/// 读取指定本机浏览器资料中匹配 `hosts` 的有效站点 Cookie。
pub fn read_cookies_for_hosts(
    profile: &LocalBrowserProfile,
    hosts: &[HostPattern],
) -> Result<Vec<Cookie>, Error> {
    if hosts.is_empty() {
        return Err(Error::InvalidInput(
            "该插件未声明网站域名，不支持从浏览器读取 Cookie".to_owned(),
        ));
    }
    match profile.kind {
        LocalBrowserKind::Firefox => read_firefox_cookies(&profile.cookie_path, hosts),
        LocalBrowserKind::Safari => read_safari_cookies(&profile.cookie_path, hosts),
        LocalBrowserKind::Chrome
        | LocalBrowserKind::Arc
        | LocalBrowserKind::Edge
        | LocalBrowserKind::Brave
        | LocalBrowserKind::Chromium => {
            read_chromium_cookies(profile.kind, &profile.cookie_path, hosts)
        }
    }
}

/// 规范化浏览器 Cookie 域名并判断是否带前导点（RFC 6265 域 Cookie）。
fn normalize_cookie_domain(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    let is_domain_cookie = trimmed.starts_with('.');
    let clean = trimmed
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (clean, is_domain_cookie)
}

/// 判断主机名是否为 PSL 显式收录的裸公共后缀（如 `com` / `co.uk` / `github.io`；`localhost` 与内网主机返回 `false`）。
pub(crate) fn is_known_public_suffix(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    !h.is_empty()
        && psl::suffix(h.as_bytes())
            .is_some_and(|s| s.typ().is_some() && s.as_bytes() == h.as_bytes())
}

/// 判断主机名是否为合法可注册域或其子域（绝非 `com` / `co.uk` / `github.io` 等裸公共后缀）。
pub(crate) fn is_registrable_host(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    !h.is_empty() && psl::domain_str(&h).is_some() && !is_known_public_suffix(&h)
}

pub(crate) fn host_matches_patterns(cookie_domain: &str, patterns: &[HostPattern]) -> bool {
    let (dom, is_domain_cookie) = normalize_cookie_domain(cookie_domain);
    if dom.is_empty() {
        return false;
    }
    let dom_registrable = is_registrable_host(&dom);
    for pat in patterns {
        match pat {
            HostPattern::Exact(target) => {
                // 拒绝把 PSL 显式收录的裸公共后缀（如 `com` / `co.uk`）当作合法精确匹配目标，正常放行 `localhost` 等本地主机
                if is_known_public_suffix(target) {
                    continue;
                }
                if target == &dom {
                    return true;
                }
                // RFC 6265：带前导点的域 Cookie（如 `.github.com`）适用于其子域（如 `api.github.com`），绝不接受公共后缀
                if is_domain_cookie && dom_registrable && target.ends_with(&format!(".{dom}")) {
                    return true;
                }
            }
            HostPattern::Subdomains(target) => {
                // 拒绝 `*.com` / `*.co.uk` / `*.github.io` 等公共后缀通配模式
                if !is_registrable_host(target) {
                    continue;
                }
                if dom.ends_with(&format!(".{target}")) {
                    return true;
                }
                // `*.example.com` 仅可接收顶域的域 Cookie（`.example.com`），绝不放行顶域 host-only Cookie
                if is_domain_cookie
                    && dom_registrable
                    && (target == &dom || target.ends_with(&format!(".{dom}")))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// 单个浏览器 Cookie 数据库允许复制读取的最大体积（128 MiB），防止损坏或异常巨型文件拖垮内存。
const MAX_SQLITE_COOKIE_BYTES: u64 = 128 * 1024 * 1024;
/// Safari 二进制 Cookie 文件最大允许读取体积（64 MiB）。
const MAX_SAFARI_COOKIE_BYTES: u64 = 64 * 1024 * 1024;

fn open_regular_nofollow(
    src: &Path,
    permission_msg: &str,
    open_prefix: &str,
) -> Result<std::fs::File, Error> {
    let sym = std::fs::symlink_metadata(src).map_err(|err| {
        if err.kind() == std::io::ErrorKind::PermissionDenied {
            Error::InvalidInput(permission_msg.to_owned())
        } else {
            Error::InvalidInput(format!("{open_prefix}：{err}"))
        }
    })?;
    if !sym.file_type().is_file() {
        return Err(Error::InvalidInput(
            "拒绝读取符号链接或非普通文件".to_owned(),
        ));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(src).map_err(|err| {
        if err.kind() == std::io::ErrorKind::PermissionDenied {
            Error::InvalidInput(permission_msg.to_owned())
        } else {
            Error::InvalidInput(format!("{open_prefix}：{err}"))
        }
    })?;
    let meta = file
        .metadata()
        .map_err(|err| Error::InvalidInput(format!("{open_prefix}：{err}")))?;
    if !meta.file_type().is_file() {
        return Err(Error::InvalidInput("拒绝读取非普通文件".to_owned()));
    }
    Ok(file)
}

fn copy_bounded_regular_file(
    src: &Path,
    dst: &Path,
    max_bytes: u64,
    permission_msg: &str,
    open_prefix: &str,
) -> Result<(), Error> {
    let file = open_regular_nofollow(src, permission_msg, open_prefix)?;
    let mut reader = file.take(max_bytes.saturating_add(1));
    let mut writer = std::fs::File::create(dst)
        .map_err(|err| Error::InvalidInput(format!("创建临时 Cookie 副本失败：{err}")))?;
    let written = std::io::copy(&mut reader, &mut writer)
        .map_err(|err| Error::InvalidInput(format!("复制浏览器 Cookie 数据库失败：{err}")))?;
    if written > max_bytes {
        return Err(Error::InvalidInput(
            "浏览器 Cookie 数据库体积超出安全上限".to_owned(),
        ));
    }
    Ok(())
}

fn read_bounded_regular_file(
    src: &Path,
    max_bytes: u64,
    permission_msg: &str,
    open_prefix: &str,
) -> Result<Vec<u8>, Error> {
    let file = open_regular_nofollow(src, permission_msg, open_prefix)?;
    let mut reader = file.take(max_bytes.saturating_add(1));
    let mut buf = Vec::new();
    reader
        .read_to_end(&mut buf)
        .map_err(|err| Error::InvalidInput(format!("{open_prefix}：{err}")))?;
    if (buf.len() as u64) > max_bytes {
        return Err(Error::InvalidInput(
            "Safari Cookie 文件体积超出安全上限".to_owned(),
        ));
    }
    Ok(buf)
}

fn copy_sqlite_to_temp(src: &Path) -> Result<(tempfile::TempDir, PathBuf), Error> {
    const PERM_MSG: &str = "没有权限读取该浏览器 Cookie 文件（macOS 上请在「系统设置 → 隐私与安全性 → 完全磁盘访问权限」中允许 Solen）";
    let tmp = tempfile::tempdir()
        .map_err(|err| Error::InvalidInput(format!("创建临时目录失败：{err}")))?;
    let dst = tmp.path().join("cookies.sqlite");
    copy_bounded_regular_file(
        src,
        &dst,
        MAX_SQLITE_COOKIE_BYTES,
        PERM_MSG,
        "无法访问浏览器 Cookie 数据库",
    )?;
    for suffix in ["-wal", "-shm"] {
        let mut sidecar_os = src.as_os_str().to_os_string();
        sidecar_os.push(suffix);
        let sidecar = PathBuf::from(sidecar_os);
        if std::fs::symlink_metadata(&sidecar).is_ok_and(|m| m.file_type().is_file()) {
            let _ = copy_bounded_regular_file(
                &sidecar,
                &tmp.path().join(format!("cookies.sqlite{suffix}")),
                MAX_SQLITE_COOKIE_BYTES,
                PERM_MSG,
                "无法访问浏览器 Cookie 日志文件",
            );
        }
    }
    Ok((tmp, dst))
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn read_firefox_cookies(db_path: &Path, hosts: &[HostPattern]) -> Result<Vec<Cookie>, Error> {
    let (_tmp, copied) = copy_sqlite_to_temp(db_path)?;
    let conn =
        rusqlite::Connection::open_with_flags(&copied, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|err| Error::InvalidInput(format!("打开 Firefox Cookie 数据库失败：{err}")))?;
    let now = now_unix_secs();
    let mut stmt = conn
        .prepare("SELECT host, name, value, path, isSecure, expiry FROM moz_cookies")
        .map_err(|err| Error::InvalidInput(format!("读取 Firefox Cookie 表失败：{err}")))?;
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })
        .map_err(|err| Error::InvalidInput(format!("查询 Firefox Cookie 失败：{err}")))?;
    for row in rows.flatten() {
        let (host, name, value, path, is_secure, expiry) = row;
        if expiry < 0 || (expiry > 0 && expiry < now) {
            continue;
        }
        if !host_matches_patterns(&host, hosts) {
            continue;
        }
        let (clean_domain, include_subdomains) = normalize_cookie_domain(&host);
        let norm_path = if path.is_empty() {
            "/".to_owned()
        } else {
            path
        };
        if !seen.insert((clean_domain.clone(), norm_path.clone(), name.clone())) {
            continue;
        }
        out.push(Cookie {
            domain: clean_domain,
            include_subdomains,
            name,
            value,
            path: norm_path,
            secure: is_secure != 0,
            expires: (expiry > 0).then_some(expiry),
        });
    }
    Ok(out)
}

fn read_safari_cookies(path: &Path, hosts: &[HostPattern]) -> Result<Vec<Cookie>, Error> {
    let data = read_bounded_regular_file(
        path,
        MAX_SAFARI_COOKIE_BYTES,
        "读取 Safari Cookie 需要授权：请在「系统设置 → 隐私与安全性 → 完全磁盘访问权限」中勾选 Solen",
        "读取 Safari Cookie 文件失败",
    )?;
    parse_safari_binarycookies(&data, hosts, now_unix_secs())
}

/// 解析 macOS Safari `Cookies.binarycookies` 二进制格式并按 `hosts` 过滤。
pub(crate) fn parse_safari_binarycookies(
    data: &[u8],
    hosts: &[HostPattern],
    now_unix: i64,
) -> Result<Vec<Cookie>, Error> {
    if data.len() < 8 || &data[0..4] != b"cook" {
        return Err(Error::InvalidInput("Safari Cookie 文件格式无效".to_owned()));
    }
    let page_count = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
    let header_end = 8usize
        .checked_add(page_count.saturating_mul(4))
        .ok_or_else(|| Error::InvalidInput("Safari Cookie 页表溢出".to_owned()))?;
    if data.len() < header_end {
        return Err(Error::InvalidInput("Safari Cookie 页表截断".to_owned()));
    }
    let mut page_sizes = Vec::with_capacity(page_count);
    for i in 0..page_count {
        let off = 8 + i * 4;
        page_sizes.push(
            u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize,
        );
    }
    // Mac epoch (2001-01-01) -> Unix epoch offset
    const MAC_EPOCH_OFFSET: f64 = 978_307_200.0;
    let mut cursor = header_end;
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for page_size in page_sizes {
        let Some(page) = data.get(cursor..cursor.saturating_add(page_size)) else {
            break;
        };
        cursor = cursor.saturating_add(page_size);
        if page.len() < 8 {
            continue;
        }
        let cookie_count = u32::from_le_bytes([page[4], page[5], page[6], page[7]]) as usize;
        for j in 0..cookie_count {
            let off_pos = 8 + j * 4;
            let Some(off_bytes) = page.get(off_pos..off_pos + 4) else {
                break;
            };
            let rec_start =
                u32::from_le_bytes([off_bytes[0], off_bytes[1], off_bytes[2], off_bytes[3]])
                    as usize;
            let Some(rec_tail) = page.get(rec_start..) else {
                continue;
            };
            if rec_tail.len() < 48 {
                continue;
            }
            let rec_size =
                u32::from_le_bytes([rec_tail[0], rec_tail[1], rec_tail[2], rec_tail[3]]) as usize;
            if rec_size < 48 || rec_size > rec_tail.len() {
                continue;
            }
            let rec = &rec_tail[..rec_size];
            let flags = u32::from_le_bytes([rec[8], rec[9], rec[10], rec[11]]);
            let url_off = u32::from_le_bytes([rec[16], rec[17], rec[18], rec[19]]) as usize;
            let name_off = u32::from_le_bytes([rec[20], rec[21], rec[22], rec[23]]) as usize;
            let path_off = u32::from_le_bytes([rec[24], rec[25], rec[26], rec[27]]) as usize;
            let val_off = u32::from_le_bytes([rec[28], rec[29], rec[30], rec[31]]) as usize;
            let exp_mac = f64::from_le_bytes([
                rec[40], rec[41], rec[42], rec[43], rec[44], rec[45], rec[46], rec[47],
            ]);
            if !exp_mac.is_finite() {
                continue;
            }
            let exp_unix_f = (exp_mac + MAC_EPOCH_OFFSET).floor();
            if exp_unix_f <= 0.0 || exp_unix_f < now_unix as f64 {
                continue;
            }
            let exp_unix = exp_unix_f as i64;
            let Some(domain_raw) = read_cstr(rec, url_off) else {
                continue;
            };
            if !host_matches_patterns(&domain_raw, hosts) {
                continue;
            }
            let Some(name) = read_cstr(rec, name_off) else {
                continue;
            };
            let Some(path) = read_cstr(rec, path_off) else {
                continue;
            };
            let Some(value) = read_cstr(rec, val_off) else {
                continue;
            };
            let (clean_domain, include_subdomains) = normalize_cookie_domain(&domain_raw);
            let norm_path = if path.is_empty() {
                "/".to_owned()
            } else {
                path
            };
            if !seen.insert((clean_domain.clone(), norm_path.clone(), name.clone())) {
                continue;
            }
            out.push(Cookie {
                domain: clean_domain,
                include_subdomains,
                name,
                value,
                path: norm_path,
                secure: (flags & 1) != 0,
                expires: Some(exp_unix),
            });
        }
    }
    Ok(out)
}

fn read_cstr(buf: &[u8], offset: usize) -> Option<String> {
    let slice = buf.get(offset..)?;
    let end = slice.iter().position(|&b| b == 0)?;
    std::str::from_utf8(&slice[..end]).ok().map(str::to_owned)
}

fn read_chromium_cookies(
    kind: LocalBrowserKind,
    db_path: &Path,
    hosts: &[HostPattern],
) -> Result<Vec<Cookie>, Error> {
    let key = chromium_aes_key(kind)?;
    let (_tmp, copied) = copy_sqlite_to_temp(db_path)?;
    let conn =
        rusqlite::Connection::open_with_flags(&copied, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|err| {
                Error::InvalidInput(format!(
                    "打开 {} Cookie 数据库失败：{err}",
                    kind.display_name()
                ))
            })?;

    // Chromium `expires_utc` 使用 1601-01-01 起的微秒数
    const CHROME_EPOCH_OFFSET_SECS: i64 = 11_644_473_600;
    let now = now_unix_secs();

    let mut stmt = conn
        .prepare(
            "SELECT host_key, name, value, encrypted_value, path, is_secure, expires_utc, has_expires FROM cookies",
        )
        .map_err(|err| {
            Error::InvalidInput(format!("查询 {} Cookie 表失败：{err}", kind.display_name()))
        })?;
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Vec<u8>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })
        .map_err(|err| {
            Error::InvalidInput(format!("读取 {} Cookie 行失败：{err}", kind.display_name()))
        })?;

    for row in rows.flatten() {
        let (host_key, name, plain_val, enc_val, path, is_secure, expires_utc, has_expires) = row;
        if !host_matches_patterns(&host_key, hosts) {
            continue;
        }
        let expires = if has_expires != 0 || expires_utc != 0 {
            let exp_unix = (expires_utc / 1_000_000) - CHROME_EPOCH_OFFSET_SECS;
            if exp_unix <= 0 || exp_unix < now {
                continue;
            }
            Some(exp_unix)
        } else {
            None
        };
        let value = if !plain_val.is_empty() {
            plain_val
        } else if let Some(decrypted) = decrypt_chromium_v10(&enc_val, &key, &host_key) {
            decrypted
        } else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        let (clean_domain, include_subdomains) = normalize_cookie_domain(&host_key);
        let norm_path = if path.is_empty() {
            "/".to_owned()
        } else {
            path
        };
        if !seen.insert((clean_domain.clone(), norm_path.clone(), name.clone())) {
            continue;
        }
        out.push(Cookie {
            domain: clean_domain,
            include_subdomains,
            name,
            value,
            path: norm_path,
            secure: is_secure != 0,
            expires,
        });
    }
    Ok(out)
}

fn chromium_aes_key(kind: LocalBrowserKind) -> Result<[u8; 16], Error> {
    #[cfg(target_os = "macos")]
    {
        let (service, account) = kind
            .keychain_service()
            .ok_or_else(|| Error::InvalidInput("不支持的浏览器密钥类型".to_owned()))?;
        let output = std::process::Command::new("/usr/bin/security")
            .args(["find-generic-password", "-w", "-s", service, "-a", account])
            .output()
            .map_err(|err| Error::InvalidInput(format!("调用系统钥匙串失败：{err}")))?;
        let pass_bytes = if output.status.success() {
            let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            trimmed.into_bytes()
        } else {
            // 部分版本不带 -a 也可匹配
            let retry = std::process::Command::new("/usr/bin/security")
                .args(["find-generic-password", "-w", "-s", service])
                .output()
                .map_err(|err| Error::InvalidInput(format!("调用系统钥匙串失败：{err}")))?;
            if !retry.status.success() {
                return Err(Error::InvalidInput(format!(
                    "未能从系统钥匙串获取 {} 解密密钥（请在系统弹窗中点击「允许」或使用 Solen 浏览器扩展）",
                    kind.display_name()
                )));
            }
            String::from_utf8_lossy(&retry.stdout)
                .trim()
                .as_bytes()
                .to_vec()
        };
        Ok(pbkdf2_hmac_sha1_16(&pass_bytes, b"saltysalt", 1003))
    }
    #[cfg(target_os = "linux")]
    {
        let _ = kind;
        Ok(pbkdf2_hmac_sha1_16(b"peanuts", b"saltysalt", 1))
    }
    #[cfg(target_os = "windows")]
    {
        let _ = kind;
        Err(Error::InvalidInput(
            "Windows 上请使用已连接的 Solen 浏览器扩展同步 Chromium 浏览器登录态".to_owned(),
        ))
    }
}

/// 解密 Chromium `v10`/`v11` AES-128-CBC 密文，并自动剥离 Chrome 130+ 写入的前 32 字节 `SHA-256(host_key)` 校验前缀。
pub(crate) fn decrypt_chromium_v10(
    encrypted: &[u8],
    key: &[u8; 16],
    host_key: &str,
) -> Option<String> {
    let ciphertext = encrypted
        .strip_prefix(b"v10")
        .or_else(|| encrypted.strip_prefix(b"v11"))?;
    let iv = [b' '; 16];
    let plain = aes128_cbc_decrypt_pkcs7(ciphertext, key, &iv)?;
    // Chrome 130+ (DB version >= 24) 在明文前附带 32 字节 SHA-256(host_key)
    if plain.len() >= 32 {
        let host_hash = Sha256::digest(host_key.as_bytes());
        if plain[..32] == host_hash[..] {
            return String::from_utf8(plain[32..].to_vec()).ok();
        }
    }
    String::from_utf8(plain).ok()
}

// ---------------------------------------------------------------------------
// 自包含纯安全 Rust：SHA-1 / HMAC-SHA1 / PBKDF2-HMAC-SHA1 / AES-128-CBC
// ---------------------------------------------------------------------------

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xefcd_ab89;
    let mut h2: u32 = 0x98ba_dcfe;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xc3d2_e1f0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let off = i * 4;
            *word =
                u32::from_be_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc_u32),
                _ => (b ^ c ^ d, 0xca62_c1d6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, h) in [h0, h1, h2, h3, h4].into_iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&h.to_be_bytes());
    }
    out
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn hmac_sha1(key: &[u8], msg: &[u8]) -> [u8; 20] {
    let mut block_key = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha1_digest(key);
        block_key[..20].copy_from_slice(&hashed);
    } else {
        block_key[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= block_key[i];
        opad[i] ^= block_key[i];
    }
    let mut inner = Vec::with_capacity(64 + msg.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(msg);
    let inner_hash = sha1_digest(&inner);

    let mut outer = [0u8; 64 + 20];
    outer[..64].copy_from_slice(&opad);
    outer[64..].copy_from_slice(&inner_hash);
    sha1_digest(&outer)
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
pub(crate) fn pbkdf2_hmac_sha1_16(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 16] {
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha1(password, &salt_block);
    let mut t = u;
    for _ in 1..iterations {
        u = hmac_sha1(password, &u);
        for (tb, ub) in t.iter_mut().zip(u.iter()) {
            *tb ^= *ub;
        }
    }
    let mut key = [0u8; 16];
    key.copy_from_slice(&t[..16]);
    key
}

const AES_SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const AES_INV_SBOX: [u8; 256] = [
    0x52, 0x09, 0x6a, 0xd5, 0x30, 0x36, 0xa5, 0x38, 0xbf, 0x40, 0xa3, 0x9e, 0x81, 0xf3, 0xd7, 0xfb,
    0x7c, 0xe3, 0x39, 0x82, 0x9b, 0x2f, 0xff, 0x87, 0x34, 0x8e, 0x43, 0x44, 0xc4, 0xde, 0xe9, 0xcb,
    0x54, 0x7b, 0x94, 0x32, 0xa6, 0xc2, 0x23, 0x3d, 0xee, 0x4c, 0x95, 0x0b, 0x42, 0xfa, 0xc3, 0x4e,
    0x08, 0x2e, 0xa1, 0x66, 0x28, 0xd9, 0x24, 0xb2, 0x76, 0x5b, 0xa2, 0x49, 0x6d, 0x8b, 0xd1, 0x25,
    0x72, 0xf8, 0xf6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xd4, 0xa4, 0x5c, 0xcc, 0x5d, 0x65, 0xb6, 0x92,
    0x6c, 0x70, 0x48, 0x50, 0xfd, 0xed, 0xb9, 0xda, 0x5e, 0x15, 0x46, 0x57, 0xa7, 0x8d, 0x9d, 0x84,
    0x90, 0xd8, 0xab, 0x00, 0x8c, 0xbc, 0xd3, 0x0a, 0xf7, 0xe4, 0x58, 0x05, 0xb8, 0xb3, 0x45, 0x06,
    0xd0, 0x2c, 0x1e, 0x8f, 0xca, 0x3f, 0x0f, 0x02, 0xc1, 0xaf, 0xbd, 0x03, 0x01, 0x13, 0x8a, 0x6b,
    0x3a, 0x91, 0x11, 0x41, 0x4f, 0x67, 0xdc, 0xea, 0x97, 0xf2, 0xcf, 0xce, 0xf0, 0xb4, 0xe6, 0x73,
    0x96, 0xac, 0x74, 0x22, 0xe7, 0xad, 0x35, 0x85, 0xe2, 0xf9, 0x37, 0xe8, 0x1c, 0x75, 0xdf, 0x6e,
    0x47, 0xf1, 0x1a, 0x71, 0x1d, 0x29, 0xc5, 0x89, 0x6f, 0xb7, 0x62, 0x0e, 0xaa, 0x18, 0xbe, 0x1b,
    0xfc, 0x56, 0x3e, 0x4b, 0xc6, 0xd2, 0x79, 0x20, 0x9a, 0xdb, 0xc0, 0xfe, 0x78, 0xcd, 0x5a, 0xf4,
    0x1f, 0xdd, 0xa8, 0x33, 0x88, 0x07, 0xc7, 0x31, 0xb1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xec, 0x5f,
    0x60, 0x51, 0x7f, 0xa9, 0x19, 0xb5, 0x4a, 0x0d, 0x2d, 0xe5, 0x7a, 0x9f, 0x93, 0xc9, 0x9c, 0xef,
    0xa0, 0xe0, 0x3b, 0x4d, 0xae, 0x2a, 0xf5, 0xb0, 0xc8, 0xeb, 0xbb, 0x3c, 0x83, 0x53, 0x99, 0x61,
    0x17, 0x2b, 0x04, 0x7e, 0xba, 0x77, 0xd6, 0x26, 0xe1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0c, 0x7d,
];

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            p ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    p
}

fn aes128_expand_key(key: &[u8; 16]) -> [[u8; 16]; 11] {
    const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];
    let mut w = [[0u8; 4]; 44];
    for i in 0..4 {
        w[i] = [key[4 * i], key[4 * i + 1], key[4 * i + 2], key[4 * i + 3]];
    }
    for i in 4..44 {
        let mut temp = w[i - 1];
        if i % 4 == 0 {
            temp = [
                AES_SBOX[temp[1] as usize] ^ RCON[i / 4 - 1],
                AES_SBOX[temp[2] as usize],
                AES_SBOX[temp[3] as usize],
                AES_SBOX[temp[0] as usize],
            ];
        }
        for j in 0..4 {
            w[i][j] = w[i - 4][j] ^ temp[j];
        }
    }
    let mut rk = [[0u8; 16]; 11];
    for r in 0..11 {
        for c in 0..4 {
            rk[r][4 * c..4 * c + 4].copy_from_slice(&w[4 * r + c]);
        }
    }
    rk
}

fn aes128_decrypt_block(block: &[u8; 16], rk: &[[u8; 16]; 11]) -> [u8; 16] {
    let mut s = *block;
    for i in 0..16 {
        s[i] ^= rk[10][i];
    }
    for round in (1..10).rev() {
        // InvShiftRows
        let t1 = s[13];
        s[13] = s[9];
        s[9] = s[5];
        s[5] = s[1];
        s[1] = t1;
        s.swap(2, 10);
        s.swap(6, 14);
        let t3 = s[3];
        s[3] = s[7];
        s[7] = s[11];
        s[11] = s[15];
        s[15] = t3;
        // InvSubBytes
        for b in &mut s {
            *b = AES_INV_SBOX[*b as usize];
        }
        // AddRoundKey
        for i in 0..16 {
            s[i] ^= rk[round][i];
        }
        // InvMixColumns
        for col in 0..4 {
            let i = col * 4;
            let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
            s[i] = gf_mul(a0, 14) ^ gf_mul(a1, 11) ^ gf_mul(a2, 13) ^ gf_mul(a3, 9);
            s[i + 1] = gf_mul(a0, 9) ^ gf_mul(a1, 14) ^ gf_mul(a2, 11) ^ gf_mul(a3, 13);
            s[i + 2] = gf_mul(a0, 13) ^ gf_mul(a1, 9) ^ gf_mul(a2, 14) ^ gf_mul(a3, 11);
            s[i + 3] = gf_mul(a0, 11) ^ gf_mul(a1, 13) ^ gf_mul(a2, 9) ^ gf_mul(a3, 14);
        }
    }
    // Final round
    let t1 = s[13];
    s[13] = s[9];
    s[9] = s[5];
    s[5] = s[1];
    s[1] = t1;
    s.swap(2, 10);
    s.swap(6, 14);
    let t3 = s[3];
    s[3] = s[7];
    s[7] = s[11];
    s[11] = s[15];
    s[15] = t3;
    for b in &mut s {
        *b = AES_INV_SBOX[*b as usize];
    }
    for i in 0..16 {
        s[i] ^= rk[0][i];
    }
    s
}

pub(crate) fn aes128_cbc_decrypt_pkcs7(
    ciphertext: &[u8],
    key: &[u8; 16],
    iv: &[u8; 16],
) -> Option<Vec<u8>> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
        return None;
    }
    let rk = aes128_expand_key(key);
    let mut prev = *iv;
    let mut plain = Vec::with_capacity(ciphertext.len());
    for block in ciphertext.as_chunks::<16>().0 {
        let mut dec = aes128_decrypt_block(block, &rk);
        for i in 0..16 {
            dec[i] ^= prev[i];
        }
        plain.extend_from_slice(&dec);
        prev = *block;
    }
    let pad = *plain.last()? as usize;
    if pad == 0 || pad > 16 || pad > plain.len() {
        return None;
    }
    if !plain[plain.len() - pad..]
        .iter()
        .all(|&b| b as usize == pad)
    {
        return None;
    }
    plain.truncate(plain.len() - pad);
    Some(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pbkdf2_and_aes128_cbc_match_standard_vectors() {
        // RFC 6070: PBKDF2-HMAC-SHA1("password", "salt", 1, 16)
        let dk = pbkdf2_hmac_sha1_16(b"password", b"salt", 1);
        assert_eq!(
            dk,
            [
                0x0c, 0x60, 0xc8, 0x0f, 0x96, 0x1f, 0x0e, 0x71, 0xf3, 0xa9, 0xb5, 0x24, 0xaf, 0x60,
                0x12, 0x06,
            ]
        );

        // NIST FIPS 197 Appendix B decrypt vector: key=0001..0f, ct=69c4e0d86a7b0430d8cdb78070b4c55a -> pt=001122..ff
        let key = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let ct = [
            0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4,
            0xc5, 0x5a,
        ];
        let rk = aes128_expand_key(&key);
        let pt = aes128_decrypt_block(&ct, &rk);
        assert_eq!(
            pt,
            [
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff,
            ]
        );
    }

    #[test]
    fn firefox_reader_filters_strictly_by_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cookies.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "CREATE TABLE moz_cookies (host TEXT, name TEXT, value TEXT, path TEXT, isSecure INTEGER, expiry INTEGER)",
            [],
        )
        .unwrap();
        let future = now_unix_secs() + 3600;
        conn.execute(
            "INSERT INTO moz_cookies VALUES ('.huggingface.co', 'token', 'hf_abc', '/', 1, ?1)",
            [future],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO moz_cookies VALUES ('.unrelated.example', 'secret', 'nope', '/', 1, ?1)",
            [future],
        )
        .unwrap();
        drop(conn);

        let hosts = vec![HostPattern::Exact("huggingface.co".to_owned())];
        let found = read_firefox_cookies(&db, &hosts).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "token");
        assert_eq!(found[0].value, "hf_abc");
    }

    #[test]
    fn host_filter_rejects_public_suffixes_and_unmatched_subdomains() {
        let exact = vec![HostPattern::Exact("huggingface.co".to_owned())];
        assert!(host_matches_patterns("huggingface.co", &exact));
        assert!(host_matches_patterns(".huggingface.co", &exact));
        assert!(!host_matches_patterns(".co", &exact));
        assert!(!host_matches_patterns("other.huggingface.co", &exact));

        let api_exact = vec![HostPattern::Exact("api.github.com".to_owned())];
        assert!(host_matches_patterns(".github.com", &api_exact));
        assert!(!host_matches_patterns("github.com", &api_exact));
        assert!(!host_matches_patterns(".com", &api_exact));

        let sub = vec![HostPattern::Subdomains("github.com".to_owned())];
        assert!(host_matches_patterns("api.github.com", &sub));
        assert!(host_matches_patterns(".github.com", &sub));
        // 顶域 host-only Cookie 禁止泄漏给仅声明 *.github.com 的插件
        assert!(!host_matches_patterns("github.com", &sub));
        assert!(!host_matches_patterns("evilgithub.com", &sub));

        // 公共后缀通配与裸公共后缀必须被彻底拒绝
        let wild_tld = vec![HostPattern::Subdomains("com".to_owned())];
        assert!(!host_matches_patterns(".github.com", &wild_tld));
        assert!(!host_matches_patterns("github.com", &wild_tld));
        let wild_psl = vec![HostPattern::Subdomains("github.io".to_owned())];
        assert!(!host_matches_patterns("user.github.io", &wild_psl));
        assert!(!host_matches_patterns(
            "com",
            &[HostPattern::Exact("com".to_owned())]
        ));

        // 精确本地主机（localhost / 单标签内网主机）须正常放行
        let local = vec![HostPattern::Exact("localhost".to_owned())];
        assert!(host_matches_patterns("localhost", &local));
        assert!(!host_matches_patterns("evil.localhost", &local));
    }

    #[test]
    fn safari_binarycookies_parser_filters_hosts_and_expiry() {
        fn build_record(
            domain: &str,
            name: &str,
            path: &str,
            value: &str,
            exp_mac: f64,
        ) -> Vec<u8> {
            let mut rec = vec![0u8; 56];
            let url_off = rec.len() as u32;
            rec.extend_from_slice(domain.as_bytes());
            rec.push(0);
            let name_off = rec.len() as u32;
            rec.extend_from_slice(name.as_bytes());
            rec.push(0);
            let path_off = rec.len() as u32;
            rec.extend_from_slice(path.as_bytes());
            rec.push(0);
            let val_off = rec.len() as u32;
            rec.extend_from_slice(value.as_bytes());
            rec.push(0);
            let size = rec.len() as u32;
            rec[0..4].copy_from_slice(&size.to_le_bytes());
            rec[8..12].copy_from_slice(&1u32.to_le_bytes()); // secure
            rec[16..20].copy_from_slice(&url_off.to_le_bytes());
            rec[20..24].copy_from_slice(&name_off.to_le_bytes());
            rec[24..28].copy_from_slice(&path_off.to_le_bytes());
            rec[28..32].copy_from_slice(&val_off.to_le_bytes());
            rec[40..48].copy_from_slice(&exp_mac.to_le_bytes());
            rec
        }

        let now_unix = 1_800_000_000i64;
        let future_mac = (now_unix + 3600) as f64 - 978_307_200.0;
        let past_mac = (now_unix - 3600) as f64 - 978_307_200.0;
        let r1 = build_record(".huggingface.co", "token", "/", "hf_live", future_mac);
        let r2 = build_record(".huggingface.co", "old", "/", "expired", past_mac);
        let r3 = build_record(".other.org", "sid", "/", "nope", future_mac);
        let r4 = build_record(".huggingface.co", "ancient", "/", "revoked", -978_307_200.0);
        let r5 = build_record(".huggingface.co", "zero", "/", "epoch", 0.0);

        let mut page = Vec::new();
        page.extend_from_slice(&0x0000_0100u32.to_be_bytes());
        page.extend_from_slice(&5u32.to_le_bytes());
        let off1 = (8 + 5 * 4 + 4) as u32;
        let off2 = off1 + r1.len() as u32;
        let off3 = off2 + r2.len() as u32;
        let off4 = off3 + r3.len() as u32;
        let off5 = off4 + r4.len() as u32;
        for off in [off1, off2, off3, off4, off5] {
            page.extend_from_slice(&off.to_le_bytes());
        }
        page.extend_from_slice(&0u32.to_le_bytes());
        page.extend_from_slice(&r1);
        page.extend_from_slice(&r2);
        page.extend_from_slice(&r3);
        page.extend_from_slice(&r4);
        page.extend_from_slice(&r5);

        let mut blob = Vec::new();
        blob.extend_from_slice(b"cook");
        blob.extend_from_slice(&1u32.to_be_bytes());
        blob.extend_from_slice(&(page.len() as u32).to_be_bytes());
        blob.extend_from_slice(&page);

        let hosts = vec![HostPattern::Exact("huggingface.co".to_owned())];
        let parsed = parse_safari_binarycookies(&blob, &hosts, now_unix).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "token");
        assert_eq!(parsed[0].value, "hf_live");
        assert!(parsed[0].secure);
    }
}
