//! 只读 MP4 的元数据。先按顶层 box 的长度跨过媒体数据，再读完整的 moov，
//! 不在任意字节里搜索轨道标记。未知格式与不完整的轨道表不能作为音画配对依据。
use hs_m3u8_core::{FileInfo, Source};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaFile {
    pub info: FileInfo,
    /// 可由响应类型识别、使用其他封装的直链视频。MP4 的音画信息只采信轨道表。
    pub other_video: bool,
    pub tracks: Result<Tracks, Inspection>,
}

impl std::ops::Deref for MediaFile {
    type Target = FileInfo;
    fn deref(&self) -> &FileInfo {
        &self.info
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inspection {
    Unknown,
    Unavailable,
    Protected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tracks {
    pub video: Option<(u32, u32)>,
    pub audio: bool,
    pub duration_ms: Option<u64>,
    pub single: bool,
}

impl Tracks {
    pub fn video_only(self) -> bool {
        self.video.is_some() && !self.audio && self.single
    }
    pub fn audio_only(self) -> bool {
        self.video.is_none() && self.audio && self.single
    }
    pub fn close_to(self, other: Self) -> bool {
        self.duration_ms
            .zip(other.duration_ms)
            .is_some_and(|(a, b)| a.abs_diff(b) <= 500.min(a.min(b) / 20))
    }
}

const INITIAL: usize = 64 * 1024;
const MAX_METADATA: usize = 1024 * 1024;

/// 文件末尾的 moov 需要服务器支持区间请求。额外探测设独立时限，不影响文件本身能否保存。
pub(super) async fn inspect(source: &Source, info: &FileInfo) -> Result<Tracks, Inspection> {
    tokio::time::timeout(Duration::from_secs(4), read_tracks(source, info))
        .await
        .map_err(|_| Inspection::Unavailable)?
}

async fn read_tracks(source: &Source, info: &FileInfo) -> Result<Tracks, Inspection> {
    let load = async |offset, size| {
        crate::file::media_bytes(source, info, offset, size)
            .await
            .map_err(|_| Inspection::Unavailable)
    };
    let mut data = load(0, INITIAL).await?;
    let mut base = 0u64;
    let mut offset = 0u64;
    // 只允许跳过一次大的 mdat 或 free，防止伪造 box 触发大量请求。
    for _ in 0..32 {
        let start = usize::try_from(offset - base).map_err(|_| Inspection::Unknown)?;
        if data.len().saturating_sub(start) < 16
            && base == 0
            && info.accepts_ranges
            && info.length.is_some_and(|n| n.saturating_sub(offset) >= 16)
        {
            base = offset;
            data = load(base, INITIAL).await?;
        }
        let bytes = data
            .get((offset - base) as usize..)
            .ok_or(Inspection::Unknown)?;
        let (kind, len, header) = atom(bytes).ok_or(Inspection::Unknown)?;
        let end = offset.checked_add(len).ok_or(Inspection::Unknown)?;
        if info.length.is_some_and(|n| end > n) {
            return Err(Inspection::Unknown);
        }
        match &kind {
            b"moov" if len <= MAX_METADATA as u64 => {
                if let Some(full) = bytes.get(header..len as usize) {
                    return parse(full);
                }
                let whole = load(offset, len as usize).await?;
                if !whole.starts_with(bytes) || whole.len() != len as usize {
                    return Err(Inspection::Unavailable);
                }
                return parse(&whole[header..]);
            }
            b"ftyp" | b"free" | b"skip" | b"wide" | b"mdat" | b"uuid" | b"sidx" => offset = end,
            _ => return Err(Inspection::Unknown),
        }
    }
    Err(Inspection::Unknown)
}

fn number(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}
fn wide(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_be_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

fn atom(bytes: &[u8]) -> Option<([u8; 4], u64, usize)> {
    let (size, header) = match number(bytes, 0)? {
        1 => (wide(bytes, 8)?, 16),
        other => (u64::from(other), 8),
    };
    (size >= header as u64).then_some((bytes.get(4..8)?.try_into().ok()?, size, header))
}

fn children<'a>(mut bytes: &'a [u8], wanted: &[u8; 4]) -> Result<Vec<&'a [u8]>, Inspection> {
    let mut found = Vec::new();
    while !bytes.is_empty() {
        let (name, size, skip) = atom(bytes).ok_or(Inspection::Unknown)?;
        let size = usize::try_from(size).map_err(|_| Inspection::Unknown)?;
        let (child, rest) = bytes.split_at_checked(size).ok_or(Inspection::Unknown)?;
        if name == *wanted {
            if found.len() >= 64 {
                return Err(Inspection::Unknown);
            }
            found.push(&child[skip..]);
        }
        bytes = rest;
    }
    Ok(found)
}

fn one<'a>(bytes: &'a [u8], name: &[u8; 4]) -> Result<&'a [u8], Inspection> {
    match children(bytes, name)?.as_slice() {
        [only] => Ok(*only),
        _ => Err(Inspection::Unknown),
    }
}

fn duration(header: &[u8]) -> Option<u64> {
    let (scale, duration) = match header.first()? {
        0 => (
            number(header, 12)?,
            u64::from(number(header, 16).filter(|v| *v != u32::MAX)?),
        ),
        1 => (number(header, 20)?, wide(header, 24)?),
        _ => return None,
    };
    duration
        .checked_mul(1000)?
        .checked_div(u64::from(scale))
        .filter(|ms| *ms > 0)
}

fn parse(movie: &[u8]) -> Result<Tracks, Inspection> {
    if !children(movie, b"pssh")?.is_empty() {
        return Err(Inspection::Protected);
    }
    let mut duration_ms = duration(one(movie, b"mvhd")?);
    let mut audio = false;
    let mut video = None;
    let mut count = 0;
    for track in children(movie, b"trak")? {
        let media = one(track, b"mdia")?;
        let handler = one(media, b"hdlr")?.get(8..12).ok_or(Inspection::Unknown)?;
        match handler {
            b"vide" => {
                let header = one(track, b"tkhd")?;
                let pos = match header.first() {
                    Some(0) => 76,
                    Some(1) => 88,
                    _ => return Err(Inspection::Unknown),
                };
                let width = number(header, pos).ok_or(Inspection::Unknown)? >> 16;
                let height = number(header, pos + 4).ok_or(Inspection::Unknown)? >> 16;
                if width == 0 || height == 0 {
                    return Err(Inspection::Unknown);
                }
                video = Some((width, height));
            }
            b"soun" => audio = true,
            b"meta" | b"text" | b"subt" | b"sbtl" | b"tmcd" | b"clcp" => continue,
            _ => return Err(Inspection::Unknown),
        }
        let table = one(one(media, b"minf")?, b"stbl")?;
        let desc = one(table, b"stsd")?;
        if number(desc, 4) != Some(1) {
            return Err(Inspection::Unknown);
        }
        let (codec, len, _) = atom(&desc[8..]).ok_or(Inspection::Unknown)?;
        if len != (desc.len() - 8) as u64 {
            return Err(Inspection::Unknown);
        }
        if matches!(&codec, b"encv" | b"enca") {
            return Err(Inspection::Protected);
        }
        duration_ms = duration_ms.or_else(|| one(media, b"mdhd").ok().and_then(duration));
        count += 1;
    }
    if count == 0 {
        return Err(Inspection::Unknown);
    }
    Ok(Tracks {
        video,
        audio,
        duration_ms,
        single: count == 1,
    })
}
