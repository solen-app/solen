//! 粘贴来的文字怎么拆成要建的任务：粘贴栏、剪贴板、启动参数、转交来的链接与控制协议都经这里。

use std::path::{Path, PathBuf};

use hs_m3u8_core::Url;

use crate::{Error, curl, special_link};

/// 一次粘贴或导入最多多少行（空行不算）。
pub const MAX_LINES: usize = 2000;

/// 一次粘贴或其中一行无法解析。保留失败类别与行数供各端显示。
#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("没有链接")]
    Empty,
    #[error("一次最多 {MAX_LINES} 行，当前 {0} 行")]
    TooMany(usize),
    #[error("仅支持 http、https 链接、磁力链接与种子文件")]
    Unsupported,
    #[error("专用链接中的地址不是 http 或 https：{0}")]
    Scheme(String),
    #[error("{0}")]
    InvalidLink(special_link::SpecialLinkError),
    #[error("{0}")]
    Curl(curl::CurlError),
}

/// 拆好的一条：要建的一个任务。
#[derive(Clone, PartialEq, Eq)]
pub struct Intake {
    /// http(s) 链接、磁力链接（`magnet:`，带 `xt` 参数），或种子文件的 `file:` 地址（路径以 `.torrent` 结尾，不分
    /// 大小写）
    pub url: Url,
    /// 请求时带的请求头（curl 命令里的）；磁力链接与种子文件没有
    pub headers: Vec<(String, String)>,
    /// 显式 POST 请求体（仅来自显式 POST cURL 命令；绝不写入 SQLite、明文日志或诊断包）
    pub post_body: Option<Vec<u8>>,
    /// 保存目录，绝对路径
    pub folder: PathBuf,
}

impl std::fmt::Debug for Intake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Intake")
            .field("url", &self.url.as_str())
            .field("header_count", &self.headers.len())
            .field("post_body_bytes", &self.post_body.as_ref().map(Vec::len))
            .field("folder", &self.folder)
            .finish()
    }
}

/// 粘贴的文字里没建成任务的一段。
#[derive(Debug)]
pub struct Rejected {
    /// 未收的输入。批量预览或混有 cURL 时仅保留位置，避免回显请求头。
    pub text: String,
    /// 原因：不是链接、行数太多为 [`Error::Intake`]，种子已在别的任务里为 [`Error::TorrentTaken`]，其余为建任务
    /// 时的错误
    pub reason: Box<Error>,
}

/// 把粘贴的文字 `text` 拆成要建的任务，都存到 `folder`：整段是一条 curl 命令时按一条拆（带上命令里的请求头）；否则每个
/// 非空行一条（支持单行链接、磁力链接、种子地址、专用链接或单行 curl 命令混排），某一行不合法时只那一行不收。没有非空行、
/// 超过 [`MAX_LINES`] 行、或单条 curl 命令本身拆不出时整段不收（[`Error::Intake`]）。
pub fn split(text: &str, folder: &Path) -> Result<Vec<Result<Intake, Rejected>>, Error> {
    split_text(text, folder, None)
}

/// 统计是否达到批量预览门槛时，按全部输入或仅按可解析输入计算。
#[derive(Clone, Copy)]
pub(crate) enum CountBy {
    Entries,
    ValidEntries,
}

fn numbered_lines(text: &str) -> Vec<(usize, &str)> {
    text.lines()
        .enumerate()
        .filter_map(|(index, line)| {
            let line = line.trim();
            (!line.is_empty()).then_some((index + 1, line))
        })
        .collect()
}

/// 批次可跨进程恢复，未解析的行可能包含请求头或凭据，只保留位置与错误类别。
pub(crate) fn split_text(
    text: &str,
    folder: &Path,
    batch: Option<CountBy>,
) -> Result<Vec<Result<Intake, Rejected>>, Error> {
    let lines = numbered_lines(text);
    if lines.is_empty() {
        return Err(InputError::Empty.into());
    }
    if curl::is_command(text) {
        match curl::parse(text) {
            Ok(request) => {
                return Ok(vec![Ok(Intake {
                    url: request.url,
                    headers: request.headers,
                    post_body: request.body,
                    folder: folder.to_path_buf(),
                })]);
            }
            // 预览按行报告错误，首行的命令语法错误不能阻止后续链接进入预览。
            Err(problem)
                if lines.len() > 1
                    && (matches!(batch, Some(CountBy::Entries))
                        || problem == curl::CurlError::MultipleCommands) => {}
            Err(problem) => return Err(InputError::Curl(problem).into()),
        }
    }
    if lines.len() > MAX_LINES {
        return Err(InputError::TooMany(lines.len()).into());
    }
    let hide_input = (batch.is_some() && lines.len() > 1)
        || lines.iter().any(|(_, line)| curl::is_command(line));
    let mut out = Vec::with_capacity(lines.len());
    for (number, line) in lines {
        let remaining = MAX_LINES.saturating_sub(out.len());
        match expand_url_template(line, remaining) {
            Ok(Some(expanded)) => {
                for expanded_url in expanded {
                    out.push(parse_line(&expanded_url, folder).map_err(|err| {
                        if hide_input {
                            err.at(format!("#{number}"))
                        } else {
                            err
                        }
                    }));
                }
            }
            Ok(None) => {
                if out.len() + 1 > MAX_LINES {
                    return Err(InputError::TooMany(out.len() + 1).into());
                }
                out.push(parse_line(line, folder).map_err(|err| {
                    if hide_input {
                        err.at(format!("#{number}"))
                    } else {
                        err
                    }
                }));
            }
            Err(overflow) => {
                return Err(InputError::TooMany(out.len().saturating_add(overflow)).into());
            }
        }
    }
    Ok(out)
}

/// 把选定或拖入的一组本机文件路径 `paths` 拆成要建的任务，都存到 `folder`：
/// - `.torrent` 文件转为对应的 `file:` 地址；
/// - `.txt` 文件按 UTF-8 读取并按行拆解链接（空行忽略）；
/// - 其他路径只该项记为不支持，不阻断同批其余路径。
///
/// 没有解析出任何非空项或合计超过 [`MAX_LINES`] 条时整批拒收（[`Error::Intake`]）。
pub fn split_paths(
    paths: &[PathBuf],
    folder: &Path,
) -> Result<Vec<Result<Intake, Rejected>>, Error> {
    if paths.is_empty() {
        return Err(InputError::Empty.into());
    }
    let mut items = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        let position = |line: Option<usize>| match line {
            Some(n) if paths.len() == 1 => format!("#{n}"),
            Some(n) => format!("#{}:{n}", index + 1),
            None => format!("#{}", index + 1),
        };
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("txt") => {
                let content = std::fs::read_to_string(path).map_err(|cause| Error::Io {
                    action: crate::IoAction::Read,
                    path: path.clone(),
                    cause,
                })?;
                let text_lines = numbered_lines(&content);
                if items.len() + text_lines.len() > MAX_LINES {
                    return Err(InputError::TooMany(items.len() + text_lines.len()).into());
                }
                for (number, line) in text_lines {
                    let remaining = MAX_LINES.saturating_sub(items.len());
                    match expand_url_template(line, remaining) {
                        Ok(Some(expanded)) => {
                            for expanded_url in expanded {
                                items.push(
                                    parse_line(&expanded_url, folder)
                                        .map_err(|err| err.at(position(Some(number)))),
                                );
                            }
                        }
                        Ok(None) => {
                            if items.len() + 1 > MAX_LINES {
                                return Err(InputError::TooMany(items.len() + 1).into());
                            }
                            items.push(
                                parse_line(line, folder)
                                    .map_err(|err| err.at(position(Some(number)))),
                            );
                        }
                        Err(overflow) => {
                            return Err(
                                InputError::TooMany(items.len().saturating_add(overflow)).into()
                            );
                        }
                    }
                }
            }
            Some("torrent") => {
                if items.len() + 1 > MAX_LINES {
                    return Err(InputError::TooMany(items.len() + 1).into());
                }
                match Url::from_file_path(path) {
                    Ok(url) if torrent_source(&url) => items.push(Ok(Intake {
                        url,
                        headers: Vec::new(),
                        post_body: None,
                        folder: folder.to_path_buf(),
                    })),
                    _ => items.push(Err(Rejected {
                        text: position(None),
                        reason: Box::new(InputError::Unsupported.into()),
                    })),
                }
            }
            Some("webloc" | "url" | "desktop") => {
                const MAX_SHORTCUT_BYTES: u64 = 1024 * 1024;
                if items.len() + 1 > MAX_LINES {
                    return Err(InputError::TooMany(items.len() + 1).into());
                }
                let meta = std::fs::metadata(path).map_err(|cause| Error::Io {
                    action: crate::IoAction::Read,
                    path: path.clone(),
                    cause,
                })?;
                if meta.len() > MAX_SHORTCUT_BYTES {
                    items.push(Err(Rejected {
                        text: position(None),
                        reason: Box::new(InputError::Unsupported.into()),
                    }));
                    continue;
                }
                let bytes = std::fs::read(path).map_err(|cause| Error::Io {
                    action: crate::IoAction::Read,
                    path: path.clone(),
                    cause,
                })?;
                match extract_shortcut_url_bytes(&bytes, ext.as_deref().unwrap_or("")) {
                    Some(url_str) => items
                        .push(parse_line(&url_str, folder).map_err(|err| err.at(position(None)))),
                    None => items.push(Err(Rejected {
                        text: position(None),
                        reason: Box::new(InputError::Unsupported.into()),
                    })),
                }
            }
            _ => {
                if items.len() + 1 > MAX_LINES {
                    return Err(InputError::TooMany(items.len() + 1).into());
                }
                items.push(Err(Rejected {
                    text: position(None),
                    reason: Box::new(InputError::Unsupported.into()),
                }));
            }
        }
    }
    if items.is_empty() {
        return Err(InputError::Empty.into());
    }
    Ok(items)
}

impl Rejected {
    fn at(self, position: String) -> Self {
        // 错误本身也可能含参数值、Cookie 文件名或专用链接解码出的地址。
        let reason = match *self.reason {
            Error::Intake(InputError::Curl(curl::CurlError::Unclosed)) => {
                Error::InvalidInput("cURL 命令不完整，请单独粘贴完整命令".to_owned())
            }
            Error::Intake(InputError::Curl(_)) => {
                Error::InvalidInput("无法解析 cURL 命令".to_owned())
            }
            Error::Intake(InputError::Scheme(_)) => {
                Error::InvalidInput("专用链接中的地址不是 http 或 https".to_owned())
            }
            reason => reason,
        };
        Self {
            text: position,
            reason: Box::new(reason),
        }
    }
}

fn parse_line(line: &str, folder: &Path) -> Result<Intake, Rejected> {
    if curl::is_command(line) {
        return match curl::parse(line) {
            Ok(request) => Ok(Intake {
                url: request.url,
                headers: request.headers,
                post_body: request.body,
                folder: folder.to_path_buf(),
            }),
            Err(problem) => Err(Rejected {
                text: line.to_owned(),
                reason: Box::new(InputError::Curl(problem).into()),
            }),
        };
    }
    match link(line) {
        Ok(url) => Ok(Intake {
            url,
            headers: Vec::new(),
            post_body: None,
            folder: folder.to_path_buf(),
        }),
        Err(why) => Err(Rejected {
            text: line.to_owned(),
            reason: Box::new(why.into()),
        }),
    }
}

/// 一行文字里的链接：磁力链接或种子文件的地址（见 [`torrent_link`]），迅雷等专用链接里的地址（见
/// [`special_link::unwrap`]），或 http(s) 链接；都不是时为给用户的原因。
pub(crate) fn link(line: &str) -> Result<Url, InputError> {
    if let Some(url) = torrent_link(line) {
        return Ok(url);
    }
    if let Some(url) = parse_ed2k_url(line) {
        return Ok(url);
    }
    let inner = special_link::unwrap(line)
        .transpose()
        .map_err(InputError::InvalidLink)?;
    match inner {
        Some(inner) => http_link(&inner).ok_or(InputError::Scheme(inner)),
        None => http_link(line).ok_or(InputError::Unsupported),
    }
}

/// 解析 eD2k 链接（兼容 `ed2k://|file|...` 与 `ed2k:|file|...`），统一存为 RFC 3986 合法的 `ed2k:|...` 形式。
pub fn parse_ed2k_url(text: &str) -> Option<Url> {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    let normalized = if lower.starts_with("ed2k://|") {
        format!("ed2k:{}", &trimmed[7..])
    } else if lower.starts_with("ed2k:|") {
        trimmed.to_owned()
    } else {
        return None;
    };
    let parts: Vec<&str> = normalized.split('|').collect();
    if parts.len() < 6 || !parts[1].eq_ignore_ascii_case("file") || parts[2].is_empty() {
        return None;
    }
    Url::parse(&normalized)
        .ok()
        .filter(|u| u.scheme() == "ed2k")
}

fn http_link(text: &str) -> Option<Url> {
    Url::parse(text.trim())
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
}

/// `text`（去掉首尾空白）是磁力链接、种子文件的地址（见 [`torrent_source`]），或纯 40 位十六进制 / 32 位 Base32
/// InfoHash 时，返回对应地址（纯 InfoHash 自动补全为 `magnet:?xt=urn:btih:<40位小写十六进制>`）。
fn torrent_link(text: &str) -> Option<Url> {
    let trimmed = text.trim();
    if let Some(url) = Url::parse(trimmed).ok().filter(torrent_source) {
        if url.scheme() == "magnet" && crate::magnet_info_hash(&url).is_none() {
            return None;
        }
        return Some(url);
    }
    info_hash_magnet(trimmed)
}

/// 纯 40 位十六进制或 32 位 RFC 4648 Base32（不含填充）InfoHash 补全为标准磁力链接。
fn info_hash_magnet(text: &str) -> Option<Url> {
    let hex = if text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        text.to_ascii_lowercase()
    } else if text.len() == 32 {
        let bytes = decode_base32_20(text)?;
        let mut out = String::with_capacity(40);
        for byte in bytes {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
        }
        out
    } else {
        return None;
    };
    Url::parse(&format!("magnet:?xt=urn:btih:{hex}")).ok()
}

/// 将 32 字符 RFC 4648 Base32（大小写不敏感，仅含 `A-Z` 与 `2-7`）精确解码为 20 字节 SHA-1 InfoHash。
fn decode_base32_20(text: &str) -> Option<[u8; 20]> {
    let bytes = text.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0u8; 20];
    let mut bit_buf: u32 = 0;
    let mut bits: u32 = 0;
    let mut index = 0usize;
    for &b in bytes {
        let val = match b.to_ascii_uppercase() {
            b'A'..=b'Z' => b.to_ascii_uppercase() - b'A',
            b'2'..=b'7' => b - b'2' + 26,
            _ => return None,
        };
        bit_buf = (bit_buf << 5) | u32::from(val);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out[index] = ((bit_buf >> bits) & 0xff) as u8;
            index += 1;
        }
    }
    (index == 20 && bits == 0).then_some(out)
}

/// `url` 是磁力链接（`magnet:`，带 `xt` 参数）或种子文件的 `file:` 地址（路径以 `.torrent` 结尾，不分大小写）。
pub(crate) fn torrent_source(url: &Url) -> bool {
    match url.scheme() {
        "magnet" => url.query_pairs().any(|(name, _)| name == "xt"),
        "file" => url.path().to_ascii_lowercase().ends_with(".torrent"),
        _ => false,
    }
}

/// 解析单个地址模板区间：`[001-100]`、`[10-1:2]`、`[a-z]`、`[Z-A:2]`。
enum TemplateRange {
    Number {
        start: u64,
        end: u64,
        step: u64,
        width: usize,
    },
    Alpha {
        start: u8,
        end: u8,
        step: u8,
    },
}

impl TemplateRange {
    fn parse(spec: &str) -> Option<Self> {
        let (range_part, step_part) = match spec.split_once(':') {
            Some((r, s)) => (r, Some(s)),
            None => (spec, None),
        };
        let (start_s, end_s) = range_part.split_once('-')?;
        if start_s.is_empty() || end_s.is_empty() {
            return None;
        }
        if start_s.bytes().all(|b| b.is_ascii_digit()) && end_s.bytes().all(|b| b.is_ascii_digit())
        {
            // 限制数字区间字面长度（u64 最多 20 位），防止恶意超长前导零触发内存放大
            if start_s.len() > 20 || end_s.len() > 20 {
                return None;
            }
            let start: u64 = start_s.parse().ok()?;
            let end: u64 = end_s.parse().ok()?;
            let step: u64 = match step_part {
                Some(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
                    s.parse().ok()?
                }
                Some(_) => return None,
                None => 1,
            };
            if step == 0 {
                return None;
            }
            let padded = (start_s.len() > 1 && start_s.starts_with('0'))
                || (end_s.len() > 1 && end_s.starts_with('0'));
            let width = if padded {
                start_s.len().max(end_s.len())
            } else {
                0
            };
            return Some(Self::Number {
                start,
                end,
                step,
                width,
            });
        }
        if start_s.len() == 1 && end_s.len() == 1 {
            let start = start_s.as_bytes()[0];
            let end = end_s.as_bytes()[0];
            let same_case = (start.is_ascii_lowercase() && end.is_ascii_lowercase())
                || (start.is_ascii_uppercase() && end.is_ascii_uppercase());
            if !same_case {
                return None;
            }
            let step: u8 = match step_part {
                Some(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
                    s.parse().ok()?
                }
                Some(_) => return None,
                None => 1,
            };
            if step == 0 {
                return None;
            }
            return Some(Self::Alpha { start, end, step });
        }
        None
    }

    fn count(&self) -> usize {
        match *self {
            Self::Number {
                start, end, step, ..
            } => {
                let diff = start.abs_diff(end);
                usize::try_from(diff / step)
                    .ok()
                    .and_then(|n| n.checked_add(1))
                    .unwrap_or(usize::MAX)
            }
            Self::Alpha { start, end, step } => {
                let diff = start.abs_diff(end);
                usize::from(diff / step) + 1
            }
        }
    }

    fn values(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.count().min(MAX_LINES));
        match *self {
            Self::Number {
                start,
                end,
                step,
                width,
            } => {
                let mut cur = start;
                loop {
                    if width > 0 {
                        out.push(format!("{cur:0width$}"));
                    } else {
                        out.push(cur.to_string());
                    }
                    if start <= end {
                        let Some(next) = cur.checked_add(step) else {
                            break;
                        };
                        if next > end {
                            break;
                        }
                        cur = next;
                    } else {
                        let Some(next) = cur.checked_sub(step) else {
                            break;
                        };
                        if next < end {
                            break;
                        }
                        cur = next;
                    }
                }
            }
            Self::Alpha { start, end, step } => {
                let mut cur = start;
                loop {
                    out.push((cur as char).to_string());
                    if start <= end {
                        let Some(next) = cur.checked_add(step) else {
                            break;
                        };
                        if next > end {
                            break;
                        }
                        cur = next;
                    } else {
                        let Some(next) = cur.checked_sub(step) else {
                            break;
                        };
                        if next < end {
                            break;
                        }
                        cur = next;
                    }
                }
            }
        }
        out
    }
}

/// 展开 `http://` 或 `https://` 行中的 `[001-100]` / `[a-z]` 地址模板。
/// - 跳过 `scheme://[ipv6]` 主机方括号，不误伤 IPv6 地址；
/// - 未包含合法模板时返回 `Ok(None)`；
/// - 展开结果超过 `budget` 时立即返回 `Err(总展开条数)` 防止组合爆炸。
fn expand_url_template(line: &str, budget: usize) -> Result<Option<Vec<String>>, usize> {
    let trimmed = line.trim();
    let lower_prefix = trimmed.get(..8).unwrap_or(trimmed).to_ascii_lowercase();
    let after_scheme = if lower_prefix.starts_with("https://") {
        8
    } else if lower_prefix.starts_with("http://") {
        7
    } else {
        return Ok(None);
    };
    if !trimmed[after_scheme..].contains('[') {
        return Ok(None);
    }

    // 跳过 IPv6 字面量主机（例如 `http://[::1]:8080/...` 或 `http://user@[::1]/...`）
    let authority_end = trimmed[after_scheme..]
        .find(['/', '?', '#'])
        .map_or(trimmed.len(), |offset| after_scheme + offset);
    let mut scan_start = after_scheme;
    let host_start = trimmed[after_scheme..authority_end]
        .rfind('@')
        .map_or(after_scheme, |at| after_scheme + at + 1);
    if trimmed.as_bytes().get(host_start) == Some(&b'[')
        && let Some(close) = trimmed[host_start..authority_end].find(']')
    {
        scan_start = host_start + close + 1;
    }

    enum Part<'a> {
        Literal(&'a str),
        Range(TemplateRange),
    }

    const MAX_TEMPLATE_SEGMENTS: usize = 8;
    let mut parts: Vec<Part<'_>> = Vec::new();
    let mut literal_start = 0usize;
    let mut cursor = scan_start;
    let mut range_count = 0usize;
    let mut total: usize = 1;

    while let Some(rel_open) = trimmed[cursor..].find('[') {
        let open = cursor + rel_open;
        let Some(rel_close) = trimmed[open + 1..].find(']') else {
            break;
        };
        let close = open + 1 + rel_close;
        let inner = &trimmed[open + 1..close];
        if let Some(range) = TemplateRange::parse(inner) {
            range_count += 1;
            if range_count > MAX_TEMPLATE_SEGMENTS {
                return Ok(None);
            }
            total = total.saturating_mul(range.count());
            if total > budget {
                return Err(total);
            }
            if open > literal_start {
                parts.push(Part::Literal(&trimmed[literal_start..open]));
            }
            parts.push(Part::Range(range));
            literal_start = close + 1;
            cursor = close + 1;
        } else {
            cursor = open + 1;
        }
    }

    if range_count == 0 {
        return Ok(None);
    }
    if literal_start < trimmed.len() {
        parts.push(Part::Literal(&trimmed[literal_start..]));
    }

    let mut expanded = vec![String::new()];
    for part in parts {
        match part {
            Part::Literal(lit) => {
                for item in &mut expanded {
                    item.push_str(lit);
                }
            }
            Part::Range(range) => {
                let vals = range.values();
                let mut next = Vec::with_capacity(expanded.len().saturating_mul(vals.len()));
                for prefix in &expanded {
                    for val in &vals {
                        let mut combined = String::with_capacity(prefix.len() + val.len());
                        combined.push_str(prefix);
                        combined.push_str(val);
                        next.push(combined);
                    }
                }
                expanded = next;
            }
        }
    }
    Ok(Some(expanded))
}

/// 从浏览器拖拽生成的快捷方式文件文本（macOS XML `.webloc`、Windows `.url`、Linux `.desktop`）提取目标下载链接。
pub fn extract_shortcut_url(content: &str, ext_lower: &str) -> Option<String> {
    match ext_lower {
        "webloc" => {
            // XML plist: 先定位 `<key>URL</key>`，再取紧随其后的 `<string>...</string>`，避免多键 plist 误提取其他字段
            let key_tag = "<key>URL</key>";
            let after_key = &content[content.find(key_tag)? + key_tag.len()..];
            let start = after_key.find("<string>")? + "<string>".len();
            let end = after_key[start..].find("</string>")?;
            let raw = after_key[start..start + end].trim();
            // `&amp;` 放最后反转义，防止 `&amp;lt;` 发生二次反转义
            let unescaped = raw
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&amp;", "&");
            (!unescaped.is_empty()).then_some(unescaped)
        }
        "url" | "desktop" => {
            for line in content.lines() {
                let trimmed = line.trim();
                if let Some((key, val)) = trimmed.split_once('=')
                    && key.trim().eq_ignore_ascii_case("url")
                {
                    let target = val.trim();
                    if !target.is_empty() {
                        return Some(target.to_owned());
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// 从快捷方式文件原始字节提取链接：`.url`/`.desktop` 兼容含非 UTF-8 注释的文件；
/// 二进制 plist（`bplist00`）或无法识别的 `.webloc` 返回 `None` 供上层单条拒绝，不拖垮同批其他文件。
fn extract_shortcut_url_bytes(bytes: &[u8], ext_lower: &str) -> Option<String> {
    match ext_lower {
        "webloc" => {
            let text = std::str::from_utf8(bytes).ok()?;
            extract_shortcut_url(text, "webloc")
        }
        "url" | "desktop" => {
            let text = String::from_utf8_lossy(bytes);
            extract_shortcut_url(&text, ext_lower)
        }
        _ => None,
    }
}

/// 从拖拽的纯文本、多行选区或 HTML 片段（`href="..."`）中按出现顺序去重提取所有可下载链接（http/https/magnet/专链）。
pub fn extract_links_from_text(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push_unique = |candidate: &str| {
        let cleaned = candidate.trim().trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\''
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | ','
                    | ';'
                    | '（'
                    | '）'
                    | '，'
                    | '。'
                    | '；'
                    | '：'
                    | '「'
                    | '」'
                    | '『'
                    | '』'
                    | '【'
                    | '】'
                    | '《'
                    | '》'
            )
        });
        if cleaned.is_empty() {
            return;
        }
        if link(cleaned).is_ok() && seen.insert(cleaned.to_owned()) {
            found.push(cleaned.to_owned());
        }
    };

    // 1. 先扫描 HTML `href="..."` / `href='...'`（按 ASCII 字节窗口匹配，避免非 ASCII 大小写展开导致字节索引偏移）
    let mut rest = text;
    while let Some(pos) = rest
        .as_bytes()
        .windows(5)
        .position(|w| w.eq_ignore_ascii_case(b"href="))
    {
        let after = &rest[pos + 5..];
        let trimmed = after.trim_start();
        if let Some(quote) = trimmed.chars().next().filter(|c| *c == '"' || *c == '\'') {
            let body = &trimmed[quote.len_utf8()..];
            if let Some(end) = body.find(quote) {
                let raw = body[..end].replace("&amp;", "&");
                push_unique(&raw);
                rest = &body[end + quote.len_utf8()..];
                continue;
            }
        }
        rest = after;
    }

    // 2. 再按空白与常见分隔符扫描纯文本中的链接
    for token in text.split_whitespace() {
        push_unique(token);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    fn folder() -> PathBuf {
        PathBuf::from(if cfg!(windows) { r"C:\m" } else { "/m" })
    }

    fn urls(text: &str) -> Vec<Result<String, String>> {
        split(text, &folder())
            .unwrap()
            .into_iter()
            .map(|line| match line {
                Ok(intake) => Ok(intake.url.to_string()),
                Err(rejected) => Err(rejected.text),
            })
            .collect()
    }

    /// 每个非空行一条；不是链接的只那一行不收；专用链接取里面的地址。
    #[test]
    fn lines_become_links_one_by_one() {
        let thunder = "thunder://QUFodHRwczovL2EuZXhhbXBsZS9mLnppcFpa";
        let text = format!(
            " https://a.example/x.m3u8 \n\n看这个\nmagnet:?xt=urn:btih:{HASH}&dn=a\r\n{thunder}\nfile:///tmp/A.Torrent\n"
        );
        assert_eq!(
            urls(&text),
            [
                Ok("https://a.example/x.m3u8".to_owned()),
                Err("看这个".to_owned()),
                Ok(format!("magnet:?xt=urn:btih:{HASH}&dn=a")),
                Ok("https://a.example/f.zip".to_owned()),
                Ok("file:///tmp/A.Torrent".to_owned()),
            ]
        );
        // 不带 xt 的磁力链接、不是种子的本机文件都不是链接
        assert_eq!(
            urls("magnet:?dn=a\nfile:///tmp/a.mp4"),
            [
                Err("magnet:?dn=a".to_owned()),
                Err("file:///tmp/a.mp4".to_owned())
            ]
        );
    }

    /// 整段是 curl 命令时按一条拆，带上请求头；多行也只算一条。
    #[test]
    fn a_curl_command_is_one_link_with_its_headers() {
        let lines = split(
            "curl 'https://a.example/v.m3u8' \\\n  -H 'Referer: https://a.example/'",
            &folder(),
        )
        .unwrap();
        let [Ok(intake)] = lines.as_slice() else {
            panic!("curl 命令拆成一条：{lines:?}");
        };
        assert_eq!(intake.url.as_str(), "https://a.example/v.m3u8");
        assert_eq!(
            intake.headers,
            [("Referer".to_owned(), "https://a.example/".to_owned())]
        );
        assert_eq!(intake.folder, folder());
        assert!(matches!(
            split("curl", &folder()),
            Err(Error::Intake(InputError::Curl(_)))
        ));
    }

    /// 没有非空行、超过上限时整段不收；正好到上限的收。
    #[test]
    fn empty_and_oversized_pastes_are_refused_whole() {
        assert!(matches!(
            split(" \n\n", &folder()),
            Err(Error::Intake(InputError::Empty))
        ));
        let lines = |count: usize| {
            (0..count)
                .map(|i| format!("https://a.example/{i}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(
            split(&lines(MAX_LINES), &folder()).unwrap().len(),
            MAX_LINES
        );
        assert!(matches!(
            split(&lines(MAX_LINES + 1), &folder()),
            Err(Error::Intake(InputError::TooMany(n))) if n == MAX_LINES + 1
        ));
    }

    /// 纯 40 位十六进制与 32 位 Base32 InfoHash 自动补全为 magnet: 链接；非法长度或非 Base32 字符拒绝。
    #[test]
    fn raw_info_hashes_expand_to_magnet_links() {
        let upper_hex = HASH.to_ascii_uppercase();
        // RFC 4648 Base32 编码 0123456789abcdef0123456789abcdef01234567
        let base32 = "AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH";
        let lower_base32 = base32.to_ascii_lowercase();
        let text = format!("{HASH}\n{upper_hex}\n{base32}\n{lower_base32}\n");
        let expected = format!("magnet:?xt=urn:btih:{HASH}");
        assert_eq!(
            urls(&text),
            [
                Ok(expected.clone()),
                Ok(expected.clone()),
                Ok(expected.clone()),
                Ok(expected),
            ]
        );
        // 长度不对或含 Base32 非法字符（0/1/8/9）拒绝
        let bad_b32 = "0189KZ4JVPG66AJDIVTITK6N54ASRRLH";
        assert_eq!(
            urls(&format!(
                "{}\n{}0\n{}\n{bad_b32}",
                &HASH[..39],
                HASH,
                &base32[..31]
            )),
            [
                Err(HASH[..39].to_owned()),
                Err(format!("{HASH}0")),
                Err(base32[..31].to_owned()),
                Err(bad_b32.to_owned()),
            ]
        );
    }

    /// 多行里单行 curl 与普通链接混排，以及导入 `.txt` 与多个 `.torrent` 路径列表。
    #[test]
    fn mixed_curl_lines_and_imported_paths_are_parsed() {
        let mixed = "curl 'https://a.example/1.mp4' -H 'Referer: https://a.example/'\nhttps://b.example/2.mp4";
        let items = split(mixed, &folder()).unwrap();
        assert_eq!(items.len(), 2);
        let first = items[0].as_ref().unwrap();
        assert_eq!(first.url.as_str(), "https://a.example/1.mp4");
        assert_eq!(
            first.headers,
            [("Referer".to_owned(), "https://a.example/".to_owned())]
        );
        assert_eq!(
            items[1].as_ref().unwrap().url.as_str(),
            "https://b.example/2.mp4"
        );

        let dir = std::env::temp_dir().join(format!("solen-intake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let txt = dir.join("links.txt");
        std::fs::write(
            &txt,
            "https://a.example/a.mp4\n\nhttps://a.example/b.m3u8\n",
        )
        .unwrap();
        let t1 = dir.join("one.torrent");
        let t2 = dir.join("two.TORRENT");
        let bad = dir.join("note.md");
        let parsed = split_paths(&[txt, t1, t2, bad], &folder()).unwrap();
        assert_eq!(parsed.len(), 5);
        assert!(parsed[0].is_ok());
        assert!(parsed[1].is_ok());
        assert!(parsed[2].is_ok());
        assert!(parsed[3].is_ok());
        assert!(parsed[4].is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `[001-100]`、`[a-z]` 与多段笛卡尔积模板展开，跳过 IPv6 主机且受 MAX_LINES 硬上限保护。
    #[test]
    fn url_templates_expand_numeric_alpha_and_protect_ipv6_and_limits() {
        assert_eq!(
            urls("https://cdn.example/ep-[001-003].mp4"),
            [
                Ok("https://cdn.example/ep-001.mp4".to_owned()),
                Ok("https://cdn.example/ep-002.mp4".to_owned()),
                Ok("https://cdn.example/ep-003.mp4".to_owned()),
            ]
        );
        assert_eq!(
            urls("https://cdn.example/[a-b]/[3-1:2].jpg"),
            [
                Ok("https://cdn.example/a/3.jpg".to_owned()),
                Ok("https://cdn.example/a/1.jpg".to_owned()),
                Ok("https://cdn.example/b/3.jpg".to_owned()),
                Ok("https://cdn.example/b/1.jpg".to_owned()),
            ]
        );
        // IPv6 主机字面量不会被误拆，路径里的模板仍可正常展开
        assert_eq!(
            urls("http://[::1]:8080/part-[01-02].bin"),
            [
                Ok("http://[::1]:8080/part-01.bin".to_owned()),
                Ok("http://[::1]:8080/part-02.bin".to_owned()),
            ]
        );
        assert_eq!(
            urls("http://[2001:db8::1]/plain.bin"),
            [Ok("http://[2001:db8::1]/plain.bin".to_owned())]
        );
        // 超出 MAX_LINES 组合爆炸立即拒收
        assert!(matches!(
            split("https://cdn.example/[0001-5000].bin", &folder()),
            Err(Error::Intake(InputError::TooMany(n))) if n == 5000
        ));
    }

    #[test]
    fn shortcut_files_and_mixed_dragged_text_extract_links() {
        let webloc = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>title</key><string>测试标题</string><key>URL</key><string>https://example.test/a.mp4?x=1&amp;y=2</string></dict></plist>"#;
        assert_eq!(
            extract_shortcut_url(webloc, "webloc").as_deref(),
            Some("https://example.test/a.mp4?x=1&y=2")
        );
        // 非 UTF-8 `.url` 与二进制 `bplist00` `.webloc` 不会拖垮同批其他有效文件
        let mut gbk_url =
            b"[InternetShortcut]\r\nName=\xB2\xE2\xCA\xD4\r\nURL=https://example.test/gbk.zip\r\n"
                .to_vec();
        assert_eq!(
            extract_shortcut_url_bytes(&gbk_url, "url").as_deref(),
            Some("https://example.test/gbk.zip")
        );
        gbk_url.clear();
        assert_eq!(
            extract_shortcut_url_bytes(b"bplist00\x00\xff", "webloc"),
            None
        );
        let win_url = "[InternetShortcut]\r\nURL=https://example.test/win.zip\r\n";
        assert_eq!(
            extract_shortcut_url(win_url, "url").as_deref(),
            Some("https://example.test/win.zip")
        );
        let desktop = "[Desktop Entry]\nType=Link\nURL=https://example.test/linux.iso\n";
        assert_eq!(
            extract_shortcut_url(desktop, "desktop").as_deref(),
            Some("https://example.test/linux.iso")
        );

        let mixed = format!(
            "下载链接：<a href=\"https://a.example/1.mp4?a=1&amp;b=2\">第一集</a> 和 （https://b.example/2.zip）。 以及 magnet:?xt=urn:btih:{HASH}"
        );
        assert_eq!(
            extract_links_from_text(&mixed),
            vec![
                "https://a.example/1.mp4?a=1&b=2".to_owned(),
                "https://b.example/2.zip".to_owned(),
                format!("magnet:?xt=urn:btih:{HASH}"),
            ]
        );
    }
}
