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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Intake {
    /// http(s) 链接、磁力链接（`magnet:`，带 `xt` 参数），或种子文件的 `file:` 地址（路径以 `.torrent` 结尾，不分
    /// 大小写）
    pub url: Url,
    /// 请求时带的请求头（curl 命令里的）；磁力链接与种子文件没有
    pub headers: Vec<(String, String)>,
    /// 保存目录，绝对路径
    pub folder: PathBuf,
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
    Ok(lines
        .into_iter()
        .map(|(number, line)| {
            parse_line(line, folder).map_err(|err| {
                if hide_input {
                    err.at(format!("#{number}"))
                } else {
                    err
                }
            })
        })
        .collect())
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
                    items.push(
                        parse_line(line, folder).map_err(|err| err.at(position(Some(number)))),
                    );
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
                        folder: folder.to_path_buf(),
                    })),
                    _ => items.push(Err(Rejected {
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
    let inner = special_link::unwrap(line)
        .transpose()
        .map_err(InputError::InvalidLink)?;
    match inner {
        Some(inner) => http_link(&inner).ok_or(InputError::Scheme(inner)),
        None => http_link(line).ok_or(InputError::Unsupported),
    }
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
}
