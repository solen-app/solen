//! 纯 Rust 流式 FLV 解复用器（静态精简 FFmpeg 未启用 `flv_demuxer` 时的离线兜底）：
//! - 全程流式逐 tag 读取（零整文件缓存，杜绝大文件 OOM），严格校验头偏移与单 tag 大小上限（防畸形头 DoS）；
//! - 实时响应 `CancelToken`，支持探测与无损解复用标准 FLV 中的 H.264（AVC）、HEVC（Enhanced FLV）与 AAC / MP3。

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::error::ToolboxError;
use crate::ffi::codec_ids;
use crate::safety::validate_regular_input;
use crate::types::{CancelToken, MediaProbe, StreamKind, TrackInfo};

/// FLV 魔数前缀。
pub const FLV_MAGIC: &[u8; 3] = b"FLV";
/// 单条 FLV Tag 载荷最大允许大小（64 MiB），防止恶意畸形 tag 触发堆分配 DoS。
const MAX_FLV_TAG_BYTES: usize = 64 * 1024 * 1024;

/// 解复用出的单条 FLV 轨道参数。
#[derive(Debug, Clone)]
pub struct FlvTrack {
    pub index: usize,
    pub kind: StreamKind,
    pub codec: &'static str,
    pub codec_id: u32,
    pub extradata: Vec<u8>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
}

/// 解复用出的单个 FLV 数据包（时间戳均为微秒）。
#[derive(Debug, Clone)]
pub struct FlvPacket {
    pub track_index: usize,
    pub pts_us: i64,
    pub dts_us: i64,
    pub keyframe: bool,
    pub byte_pos: u64,
    pub data: Vec<u8>,
}

/// 探测阶段得到的 FLV 头部摘要（不把载荷缓存在内存中）。
#[derive(Debug)]
pub struct FlvHeaderSummary {
    pub tracks: Vec<FlvTrack>,
    pub duration_us: Option<i64>,
    pub file_size: u64,
    pub data_offset: u64,
    video_idx: Option<usize>,
    audio_idx: Option<usize>,
}

/// 快速检查文件开头是否为 `FLV\x01`（先校验常规文件防止阻塞 FIFO）。
pub fn is_flv_file(path: &Path) -> bool {
    if validate_regular_input(path).is_err() {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut header = [0u8; 4];
    file.read_exact(&mut header).is_ok() && &header[..3] == FLV_MAGIC && header[3] == 1
}

/// 打开并校验 FLV 头，定位到首个 tag 前（使用 `Seek` 跳过扩展头，绝不分配 `data_offset` 长度缓冲）。
fn open_flv_at_tags(path: &Path) -> Result<(BufReader<File>, u64, u64), ToolboxError> {
    let file_size = validate_regular_input(path)?;
    let file = File::open(path).map_err(|e| ToolboxError::io("打开 FLV 文件", path, e))?;
    let mut reader = BufReader::new(file);
    let mut hdr = [0u8; 9];
    reader
        .read_exact(&mut hdr)
        .map_err(|e| ToolboxError::io("读取 FLV 头", path, e))?;
    if &hdr[..3] != FLV_MAGIC {
        return Err(ToolboxError::UnsupportedFormat {
            path: path.to_path_buf(),
            reason: "文件头不是有效的 FLV 格式".to_owned(),
        });
    }
    let data_offset = u64::from(u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]));
    if data_offset < 9 || data_offset > file_size {
        return Err(ToolboxError::UnsupportedFormat {
            path: path.to_path_buf(),
            reason: format!(
                "FLV 数据偏移量异常（data_offset={data_offset}，文件大小={file_size}）"
            ),
        });
    }
    if data_offset > 9 {
        reader
            .seek(SeekFrom::Start(data_offset))
            .map_err(|e| ToolboxError::io("定位 FLV 数据区", path, e))?;
    }
    Ok((reader, file_size, data_offset))
}

/// 扫描 FLV 轨道元数据与时长（流式跳过媒体载荷，不驻留任何音视频数据包到内存）。
pub fn inspect_flv(path: &Path, cancel: &CancelToken) -> Result<FlvHeaderSummary, ToolboxError> {
    let (mut reader, file_size, data_offset) = open_flv_at_tags(path)?;
    let mut pos = data_offset;
    let mut video_track: Option<FlvTrack> = None;
    let mut audio_track: Option<FlvTrack> = None;
    let mut max_pts_us: i64 = 0;

    while pos + 15 <= file_size {
        if cancel.is_cancelled() {
            return Err(ToolboxError::Cancelled);
        }
        let mut head = [0u8; 15];
        match reader.read_exact(&mut head) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(ToolboxError::io("读取 FLV 标签头", path, e)),
        }
        pos += 15;
        let tag_type = head[4] & 0x1F;
        let data_size = ((head[5] as usize) << 16) | ((head[6] as usize) << 8) | (head[7] as usize);
        if data_size > MAX_FLV_TAG_BYTES || (data_size as u64) > file_size.saturating_sub(pos) {
            break;
        }
        let ts_ms = (((head[11] as u32) << 24)
            | ((head[8] as u32) << 16)
            | ((head[9] as u32) << 8)
            | (head[10] as u32)) as i64;
        let dts_us = ts_ms * 1000;
        let next_pos = pos + data_size as u64;

        if data_size == 0 {
            continue;
        }

        // 只在尚未采集配置头或需读取 CTS 时读前几字节，其余直接 seek 跳过，零大块内存分配
        match tag_type {
            9 if video_track.is_none() => {
                let mut payload = vec![0u8; data_size];
                reader
                    .read_exact(&mut payload)
                    .map_err(|e| ToolboxError::io("读取 FLV 视频配置", path, e))?;
                if let Some(vt) = parse_video_seq_header(&payload) {
                    video_track = Some(vt);
                }
                max_pts_us = max_pts_us.max(dts_us);
            }
            8 if audio_track.is_none() => {
                let read_len = data_size.min(64);
                let mut prefix = vec![0u8; read_len];
                reader
                    .read_exact(&mut prefix)
                    .map_err(|e| ToolboxError::io("读取 FLV 音频配置", path, e))?;
                if let Some(at) = parse_audio_header(&prefix, data_size) {
                    audio_track = Some(at);
                }
                if data_size > read_len {
                    reader
                        .seek(SeekFrom::Start(next_pos))
                        .map_err(|e| ToolboxError::io("跳过 FLV 音频载荷", path, e))?;
                }
                max_pts_us = max_pts_us.max(dts_us);
            }
            8 | 9 => {
                max_pts_us = max_pts_us.max(dts_us);
                reader
                    .seek(SeekFrom::Start(next_pos))
                    .map_err(|e| ToolboxError::io("跳过 FLV 载荷", path, e))?;
            }
            _ => {
                reader
                    .seek(SeekFrom::Start(next_pos))
                    .map_err(|e| ToolboxError::io("跳过 FLV 脚本载荷", path, e))?;
            }
        }
        pos = next_pos;
    }

    let mut tracks = Vec::new();
    let video_idx = video_track.map(|mut v| {
        let idx = tracks.len();
        v.index = idx;
        tracks.push(v);
        idx
    });
    let audio_idx = audio_track.map(|mut a| {
        let idx = tracks.len();
        a.index = idx;
        tracks.push(a);
        idx
    });
    if tracks.is_empty() {
        return Err(ToolboxError::UnsupportedFormat {
            path: path.to_path_buf(),
            reason: "FLV 中未识别到支持的视频（H.264/HEVC）或音频（AAC/MP3）轨道".to_owned(),
        });
    }

    Ok(FlvHeaderSummary {
        tracks,
        duration_us: (max_pts_us > 0).then_some(max_pts_us),
        file_size,
        data_offset,
        video_idx,
        audio_idx,
    })
}

/// 流式 FLV 数据包读取器（每次仅持有 1 个数据包，支持 `CancelToken`）。
pub struct FlvStreamReader {
    path: PathBuf,
    reader: BufReader<File>,
    file_size: u64,
    pos: u64,
    video_idx: Option<usize>,
    audio_idx: Option<usize>,
    cancel: CancelToken,
}

impl FlvStreamReader {
    pub fn open(
        path: &Path,
        cancel: CancelToken,
    ) -> Result<(FlvHeaderSummary, Self), ToolboxError> {
        let summary = inspect_flv(path, &cancel)?;
        let (reader, file_size, data_offset) = open_flv_at_tags(path)?;
        let stream = Self {
            path: path.to_path_buf(),
            reader,
            file_size,
            pos: data_offset,
            video_idx: summary.video_idx,
            audio_idx: summary.audio_idx,
            cancel,
        };
        Ok((summary, stream))
    }

    /// 流式读取下一个音视频数据包；到达 EOF 返回 `Ok(None)`。
    pub fn next_packet(&mut self) -> Result<Option<FlvPacket>, ToolboxError> {
        while self.pos + 15 <= self.file_size {
            if self.cancel.is_cancelled() {
                return Err(ToolboxError::Cancelled);
            }
            let tag_start = self.pos;
            let mut head = [0u8; 15];
            match self.reader.read_exact(&mut head) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(e) => return Err(ToolboxError::io("读取 FLV 标签头", &self.path, e)),
            }
            self.pos += 15;
            let tag_type = head[4] & 0x1F;
            let data_size =
                ((head[5] as usize) << 16) | ((head[6] as usize) << 8) | (head[7] as usize);
            if data_size > MAX_FLV_TAG_BYTES
                || (data_size as u64) > self.file_size.saturating_sub(self.pos)
            {
                return Ok(None);
            }
            let next_pos = self.pos + data_size as u64;
            if data_size == 0 || !matches!(tag_type, 8 | 9) {
                self.reader
                    .seek(SeekFrom::Start(next_pos))
                    .map_err(|e| ToolboxError::io("跳过 FLV 标签", &self.path, e))?;
                self.pos = next_pos;
                continue;
            }
            let ts_ms = (((head[11] as u32) << 24)
                | ((head[8] as u32) << 16)
                | ((head[9] as u32) << 8)
                | (head[10] as u32)) as i64;
            let dts_us = ts_ms * 1000;

            let mut payload = vec![0u8; data_size];
            if let Err(e) = self.reader.read_exact(&mut payload) {
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    return Ok(None);
                }
                return Err(ToolboxError::io("读取 FLV 标签载荷", &self.path, e));
            }
            self.pos = next_pos;

            if tag_type == 9
                && let Some(vidx) = self.video_idx
                && let Some((pts_us, keyframe, slice)) = parse_video_frame(&payload, dts_us)
            {
                return Ok(Some(FlvPacket {
                    track_index: vidx,
                    pts_us,
                    dts_us,
                    keyframe,
                    byte_pos: tag_start,
                    data: slice.to_vec(),
                }));
            }
            if tag_type == 8
                && let Some(aidx) = self.audio_idx
                && let Some(slice) = parse_audio_frame(&payload)
            {
                return Ok(Some(FlvPacket {
                    track_index: aidx,
                    pts_us: dts_us,
                    dts_us,
                    keyframe: true,
                    byte_pos: tag_start,
                    data: slice.to_vec(),
                }));
            }
        }
        Ok(None)
    }
}

pub(crate) fn parse_video_seq_header(payload: &[u8]) -> Option<FlvTrack> {
    let first = *payload.first()?;
    if (first & 0x80) != 0 {
        if payload.len() >= 5 && &payload[1..5] == b"hvc1" && (first & 0x0F) == 0 {
            let extradata = payload[5..].to_vec();
            let (width, height) = parse_hvcc_dimensions(&extradata).unzip();
            return Some(FlvTrack {
                index: 0,
                kind: StreamKind::Video,
                codec: "hevc",
                codec_id: codec_ids::HEVC,
                extradata,
                width,
                height,
                sample_rate: None,
                channels: None,
            });
        }
    } else if (first & 0x0F) == 7 && payload.len() >= 5 && payload[1] == 0 {
        let extradata = payload[5..].to_vec();
        let (width, height) = parse_avcc_dimensions(&extradata).unzip();
        return Some(FlvTrack {
            index: 0,
            kind: StreamKind::Video,
            codec: "h264",
            codec_id: codec_ids::H264,
            extradata,
            width,
            height,
            sample_rate: None,
            channels: None,
        });
    }
    None
}

pub(crate) fn parse_video_frame(payload: &[u8], dts_us: i64) -> Option<(i64, bool, &[u8])> {
    let first = *payload.first()?;
    if (first & 0x80) != 0 {
        if payload.len() < 5 || &payload[1..5] != b"hvc1" {
            return None;
        }
        let frame_type = (first >> 4) & 0x07;
        let pkt_type = first & 0x0F;
        if pkt_type == 1 && payload.len() > 8 {
            let cts_ms = sign_extend_24(payload[5], payload[6], payload[7]);
            Some((dts_us + cts_ms * 1000, frame_type == 1, &payload[8..]))
        } else if pkt_type == 3 && payload.len() > 5 {
            Some((dts_us, frame_type == 1, &payload[5..]))
        } else {
            None
        }
    } else {
        let frame_type = (first >> 4) & 0x0F;
        if (first & 0x0F) == 7 && payload.len() > 5 && payload[1] == 1 {
            let cts_ms = sign_extend_24(payload[2], payload[3], payload[4]);
            Some((dts_us + cts_ms * 1000, frame_type == 1, &payload[5..]))
        } else {
            None
        }
    }
}

pub(crate) fn parse_audio_header(prefix: &[u8], full_len: usize) -> Option<FlvTrack> {
    let first = *prefix.first()?;
    let sound_format = (first >> 4) & 0x0F;
    if sound_format == 10 && prefix.len() >= 2 && prefix[1] == 0 {
        let asc_len = full_len.saturating_sub(2).min(prefix.len() - 2);
        let asc = prefix[2..2 + asc_len].to_vec();
        let (sr, ch) = parse_aac_asc(&asc);
        return Some(FlvTrack {
            index: 0,
            kind: StreamKind::Audio,
            codec: "aac",
            codec_id: codec_ids::AAC,
            extradata: asc,
            width: None,
            height: None,
            sample_rate: sr,
            channels: ch,
        });
    }
    if sound_format == 2 && full_len > 1 {
        let sr = match (first >> 2) & 0x03 {
            0 => Some(5512),
            1 => Some(11025),
            2 => Some(22050),
            _ => Some(44100),
        };
        let ch = Some(if (first & 0x01) != 0 { 2 } else { 1 });
        return Some(FlvTrack {
            index: 0,
            kind: StreamKind::Audio,
            codec: "mp3",
            codec_id: codec_ids::MP3,
            extradata: Vec::new(),
            width: None,
            height: None,
            sample_rate: sr,
            channels: ch,
        });
    }
    None
}

pub(crate) fn parse_audio_frame(payload: &[u8]) -> Option<&[u8]> {
    let first = *payload.first()?;
    let sound_format = (first >> 4) & 0x0F;
    if sound_format == 10 && payload.len() > 2 && payload[1] == 1 {
        Some(&payload[2..])
    } else if sound_format == 2 && payload.len() > 1 {
        Some(&payload[1..])
    } else {
        None
    }
}

/// 将 FLV 流式探测结果转换为统一 `MediaProbe`。
pub fn probe_flv(path: &Path) -> Result<MediaProbe, ToolboxError> {
    let cancel = CancelToken::new();
    let flv = inspect_flv(path, &cancel)?;
    let tracks = flv
        .tracks
        .iter()
        .map(|t| TrackInfo {
            index: t.index,
            kind: t.kind,
            codec: t.codec.to_owned(),
            codec_id: t.codec_id,
            language: None,
            title: None,
            is_default: true,
            is_forced: false,
            is_attached_pic: false,
            bitrate: None,
            width: t.width,
            height: t.height,
            frame_rate_milli: None,
            pixel_format: None,
            dynamic_range: None,
            sample_rate: t.sample_rate,
            channels: t.channels,
            recommended_audio_ext: if t.kind == StreamKind::Audio {
                Some(if t.codec == "mp3" { "mp3" } else { "m4a" }.to_owned())
            } else {
                None
            },
        })
        .collect();
    let bitrate = flv
        .duration_us
        .filter(|&d| d > 0)
        .map(|d| ((flv.file_size as u128) * 8_000_000 / (d as u128)) as u64);
    Ok(MediaProbe {
        path: path.to_path_buf(),
        file_size: flv.file_size,
        container: "flv".to_owned(),
        container_long: "FLV (Flash Video)".to_owned(),
        duration_us: flv.duration_us,
        bitrate,
        tracks,
        chapters: Vec::new(),
        covers: Vec::new(),
        metadata: BTreeMap::new(),
    })
}

fn sign_extend_24(b0: u8, b1: u8, b2: u8) -> i64 {
    let raw = ((b0 as i32) << 16) | ((b1 as i32) << 8) | (b2 as i32);
    if (raw & 0x0080_0000) != 0 {
        (raw | !0x00FF_FFFF) as i64
    } else {
        raw as i64
    }
}

/// 从 2+ 字节 AAC AudioSpecificConfig 中解析采样率与声道数。
pub fn parse_aac_asc(asc: &[u8]) -> (Option<u32>, Option<u32>) {
    const SAMPLE_RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    if asc.len() < 2 {
        return (None, None);
    }
    let val = u16::from_be_bytes([asc[0], asc[1]]);
    let sr_idx = ((val >> 7) & 0x0F) as usize;
    let ch = ((val >> 3) & 0x0F) as u32;
    let sr = SAMPLE_RATES.get(sr_idx).copied();
    let channels = (ch > 0).then_some(if ch == 7 { 8 } else { ch });
    (sr, channels)
}

/// 去除 H.264 / HEVC NAL 单元中的防竞争字节（`0x00 0x00 0x03` → `0x00 0x00`），返回 RBSP 字节流。
fn remove_emulation_prevention(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0usize;
    for &b in nal {
        if zeros == 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        let bit_offset = 7 - (self.bit_pos % 8);
        let byte = *self.data.get(byte_idx)?;
        self.bit_pos += 1;
        Some(((byte >> bit_offset) & 1) as u32)
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        if n > 32 {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..n {
            val = (val << 1) | self.read_bit()?;
        }
        Some(val)
    }

    fn skip_bits(&mut self, n: usize) -> Option<()> {
        let end = self.bit_pos.checked_add(n)?;
        if end > self.data.len().saturating_mul(8) {
            return None;
        }
        self.bit_pos = end;
        Some(())
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(zeros)?;
        (1u32.checked_shl(zeros as u32))?
            .checked_sub(1)?
            .checked_add(suffix)
    }

    fn read_se(&mut self) -> Option<i32> {
        let code = self.read_ue()?;
        let mag = (code / 2) as i32;
        Some(if code % 2 == 1 { mag + 1 } else { -mag })
    }
}

/// 从 H.264 `AVCDecoderConfigurationRecord` 提取首个 SPS 并解析视频显示宽高。
pub(crate) fn parse_avcc_dimensions(avcc: &[u8]) -> Option<(u32, u32)> {
    if avcc.len() < 8 || avcc[0] != 1 {
        return None;
    }
    let num_sps = (avcc[5] & 0x1F) as usize;
    if num_sps == 0 {
        return None;
    }
    let sps_len = u16::from_be_bytes([avcc[6], avcc[7]]) as usize;
    let sps_nal = avcc.get(8..8usize.checked_add(sps_len)?)?;
    if sps_nal.is_empty() || (sps_nal[0] & 0x1F) != 7 {
        return None;
    }
    let rbsp = remove_emulation_prevention(&sps_nal[1..]);
    let mut br = BitReader::new(&rbsp);
    let profile_idc = br.read_bits(8)?;
    br.skip_bits(16)?; // constraint_set flags + level_idc
    let _sps_id = br.read_ue()?;
    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane = false;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = br.read_ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane = br.read_bit()? == 1;
        }
        let _bit_depth_luma = br.read_ue()?;
        let _bit_depth_chroma = br.read_ue()?;
        br.skip_bits(1)?; // qpprime_y_zero_transform_bypass_flag
        if br.read_bit()? == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if br.read_bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let mut last_scale = 8i32;
                    let mut next_scale = 8i32;
                    for _ in 0..size {
                        if next_scale != 0 {
                            let delta = br.read_se()?;
                            if !(-128..=127).contains(&delta) {
                                return None;
                            }
                            next_scale = (last_scale + delta).rem_euclid(256);
                        }
                        if next_scale != 0 {
                            last_scale = next_scale;
                        }
                    }
                }
            }
        }
    }
    let _log2_max_frame_num = br.read_ue()?;
    let pic_order_cnt_type = br.read_ue()?;
    if pic_order_cnt_type == 0 {
        let _log2_max_poc = br.read_ue()?;
    } else if pic_order_cnt_type == 1 {
        br.skip_bits(1)?;
        let _ = br.read_se()?;
        let _ = br.read_se()?;
        let num_ref = br.read_ue()? as usize;
        if num_ref > 256 {
            return None;
        }
        for _ in 0..num_ref {
            let _ = br.read_se()?;
        }
    }
    let _max_num_ref_frames = br.read_ue()?;
    br.skip_bits(1)?; // gaps_in_frame_num_value_allowed_flag
    let pic_width_in_mbs_minus1 = br.read_ue()?;
    let pic_height_in_map_units_minus1 = br.read_ue()?;
    let frame_mbs_only_flag = br.read_bit()?;
    if frame_mbs_only_flag == 0 {
        br.skip_bits(1)?; // mb_adaptive_frame_field_flag
    }
    br.skip_bits(1)?; // direct_8x8_inference_flag
    let frame_cropping_flag = br.read_bit()?;
    let (crop_left, crop_right, crop_top, crop_bottom) = if frame_cropping_flag == 1 {
        (br.read_ue()?, br.read_ue()?, br.read_ue()?, br.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let raw_w = pic_width_in_mbs_minus1.checked_add(1)?.checked_mul(16)?;
    let raw_h = pic_height_in_map_units_minus1
        .checked_add(1)?
        .checked_mul(16)?
        .checked_mul(2 - frame_mbs_only_flag)?;
    let (sub_w, sub_h) = if separate_colour_plane || chroma_format_idc == 0 {
        (1u32, 1u32)
    } else {
        match chroma_format_idc {
            1 => (2, 2),
            2 => (2, 1),
            3 => (1, 1),
            _ => (1, 1),
        }
    };
    let crop_unit_x = sub_w;
    let crop_unit_y = sub_h.checked_mul(2 - frame_mbs_only_flag)?;
    let w = raw_w.checked_sub(
        crop_left
            .checked_add(crop_right)?
            .checked_mul(crop_unit_x)?,
    )?;
    let h = raw_h.checked_sub(
        crop_top
            .checked_add(crop_bottom)?
            .checked_mul(crop_unit_y)?,
    )?;
    (w > 0 && h > 0).then_some((w, h))
}

/// 从 HEVC `HEVCDecoderConfigurationRecord` 提取首个 SPS 并解析视频显示宽高。
pub(crate) fn parse_hvcc_dimensions(hvcc: &[u8]) -> Option<(u32, u32)> {
    if hvcc.len() < 23 {
        return None;
    }
    let num_arrays = hvcc[22] as usize;
    let mut pos = 23usize;
    for _ in 0..num_arrays {
        let array_header = *hvcc.get(pos)?;
        let nal_type = array_header & 0x3F;
        let num_nalus = u16::from_be_bytes([*hvcc.get(pos + 1)?, *hvcc.get(pos + 2)?]) as usize;
        pos += 3;
        for _ in 0..num_nalus {
            let nalu_len = u16::from_be_bytes([*hvcc.get(pos)?, *hvcc.get(pos + 1)?]) as usize;
            pos += 2;
            let nalu = hvcc.get(pos..pos.checked_add(nalu_len)?)?;
            pos += nalu_len;
            if nal_type == 33 && nalu.len() > 2 {
                // HEVC SPS NAL 头 2 字节
                let rbsp = remove_emulation_prevention(&nalu[2..]);
                return parse_hevc_sps_dimensions(&rbsp);
            }
        }
    }
    None
}

fn parse_hevc_sps_dimensions(rbsp: &[u8]) -> Option<(u32, u32)> {
    let mut br = BitReader::new(rbsp);
    br.skip_bits(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = br.read_bits(3)? as usize;
    br.skip_bits(1)?; // sps_temporal_id_nesting_flag
    // profile_tier_level(1, max_sub_layers_minus1)
    br.skip_bits(88)?; // general profile + flags + level_idc (11 bytes)
    let mut sub_layer_profile = [false; 8];
    let mut sub_layer_level = [false; 8];
    for i in 0..max_sub_layers_minus1 {
        sub_layer_profile[i] = br.read_bit()? == 1;
        sub_layer_level[i] = br.read_bit()? == 1;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            br.skip_bits(2)?;
        }
    }
    for i in 0..max_sub_layers_minus1 {
        if sub_layer_profile[i] {
            br.skip_bits(88)?;
        }
        if sub_layer_level[i] {
            br.skip_bits(8)?;
        }
    }
    let _sps_id = br.read_ue()?;
    let chroma_format_idc = br.read_ue()?;
    if chroma_format_idc == 3 {
        br.skip_bits(1)?; // separate_colour_plane_flag
    }
    let pic_w = br.read_ue()?;
    let pic_h = br.read_ue()?;
    let conf_win = br.read_bit()? == 1;
    let (left, right, top, bottom) = if conf_win {
        (br.read_ue()?, br.read_ue()?, br.read_ue()?, br.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };
    let (sub_w, sub_h) = match chroma_format_idc {
        1 => (2u32, 2u32),
        2 => (2, 1),
        _ => (1, 1),
    };
    let w = pic_w.checked_sub(left.checked_add(right)?.checked_mul(sub_w)?)?;
    let h = pic_h.checked_sub(top.checked_add(bottom)?.checked_mul(sub_h)?)?;
    (w > 0 && h > 0).then_some((w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_malformed_flv_huge_data_offset_without_allocating() {
        let mut rnd = [0u8; 6];
        let _ = getrandom::fill(&mut rnd);
        let hex: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
        let path = std::env::temp_dir().join(format!("solen-malformed-{hex}.flv"));
        // 9 字节畸形头，data_offset = u32::MAX (4 GiB)
        std::fs::write(&path, b"FLV\x01\x05\xFF\xFF\xFF\xFF").unwrap();
        let res = probe_flv(&path);
        let _ = std::fs::remove_file(&path);
        assert!(matches!(res, Err(ToolboxError::UnsupportedFormat { .. })));
    }

    #[test]
    fn avcc_sps_with_out_of_range_scaling_delta_returns_none_without_panic() {
        // 构造 High Profile (100) SPS，chroma_format_idc=1，seq_scaling_matrix_present_flag=1，
        // 第一个 scaling list 的 delta_scale 为极大的负 se(v)（超出 -128..=127 合法范围）。
        // 比特流：
        // NAL header: 0x67
        // profile_idc=100 (0x64), constraint=0x00, level_idc=31 (0x1F)
        // sps_id=0 (1), chroma_format_idc=1 (010), bit_depth_luma=0 (1), bit_depth_chroma=0 (1),
        // qpprime_y_zero_transform_bypass=0 (0), seq_scaling_matrix_present_flag=1 (1),
        // scaling_list_present[0]=1 (1), delta_scale = se(v) 极小值（00000000001 + 10 bits -> code_num > 1024 -> delta < -512）
        let sps: &[u8] = &[
            0x67, 0x64, 0x00, 0x1F, // header + profile/level
            0xAC, 0xC0, 0x00, 0x20, // sps_id..scaling_list_present + large code_num prefix
            0x00, 0x01, 0x00, 0x00,
        ];
        let mut avcc = vec![1, 0x64, 0x00, 0x1F, 0xFF, 0xE1];
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(sps);
        avcc.push(0);
        assert_eq!(parse_avcc_dimensions(&avcc), None);
    }
}
