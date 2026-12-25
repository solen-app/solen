//! 纯 Rust FLV 解复用器（静态精简 FFmpeg 未启用 `flv_demuxer` 时的离线兜底）：
//! 支持探测与无损解复用标准 FLV 中的 H.264（AVC）、HEVC（Enhanced FLV）视频与 AAC / MP3 音频。

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use crate::error::ToolboxError;
use crate::ffi::codec_ids;
use crate::types::{MediaProbe, StreamKind, TrackInfo};

/// FLV 魔数前缀。
pub const FLV_MAGIC: &[u8; 3] = b"FLV";

/// 解复用出的单条 FLV 轨道参数。
#[derive(Debug, Clone)]
pub struct FlvTrack {
    pub index: usize,
    pub kind: StreamKind,
    pub codec: &'static str,
    pub codec_id: u32,
    pub extradata: Vec<u8>,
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
    pub data: Vec<u8>,
}

/// 完整 FLV 解析结果。
#[derive(Debug)]
pub struct FlvMedia {
    pub tracks: Vec<FlvTrack>,
    pub packets: Vec<FlvPacket>,
    pub duration_us: Option<i64>,
    pub file_size: u64,
}

/// 快速检查文件开头是否为 `FLV\x01`。
pub fn is_flv_file(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut header = [0u8; 4];
    file.read_exact(&mut header).is_ok() && &header[..3] == FLV_MAGIC && header[3] == 1
}

/// 完整解析本地 FLV 文件的轨道与原始数据包。
pub fn read_flv(path: &Path) -> Result<FlvMedia, ToolboxError> {
    let file = File::open(path).map_err(|e| ToolboxError::io("打开 FLV 文件", path, e))?;
    let file_size = file
        .metadata()
        .map_err(|e| ToolboxError::io("读取 FLV 属性", path, e))?
        .len();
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
    let data_offset = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
    if data_offset > 9 {
        let mut skip = vec![0u8; data_offset - 9];
        reader
            .read_exact(&mut skip)
            .map_err(|e| ToolboxError::io("跳过 FLV 扩展头", path, e))?;
    }

    let mut video_track: Option<FlvTrack> = None;
    let mut audio_track: Option<FlvTrack> = None;
    let mut raw_packets: Vec<(bool, i64, i64, bool, Vec<u8>)> = Vec::new();
    let mut max_pts_us: i64 = 0;

    loop {
        let mut prev_size = [0u8; 4];
        match reader.read_exact(&mut prev_size) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(ToolboxError::io("读取 FLV 标签边界", path, e)),
        }
        let mut tag_hdr = [0u8; 11];
        match reader.read_exact(&mut tag_hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(ToolboxError::io("读取 FLV 标签头", path, e)),
        }
        let tag_type = tag_hdr[0] & 0x1F;
        let data_size =
            ((tag_hdr[1] as usize) << 16) | ((tag_hdr[2] as usize) << 8) | (tag_hdr[3] as usize);
        let ts_ms = (((tag_hdr[7] as u32) << 24)
            | ((tag_hdr[4] as u32) << 16)
            | ((tag_hdr[5] as u32) << 8)
            | (tag_hdr[6] as u32)) as i64;
        let dts_us = ts_ms * 1000;

        let mut payload = vec![0u8; data_size];
        if let Err(e) = reader.read_exact(&mut payload) {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                break;
            }
            return Err(ToolboxError::io("读取 FLV 标签体", path, e));
        }
        if payload.is_empty() {
            continue;
        }

        match tag_type {
            // Video tag
            9 => {
                let first = payload[0];
                let is_ex = (first & 0x80) != 0;
                if is_ex {
                    // Enhanced FLV (HEVC FourCC = hvc1)
                    if payload.len() < 5 {
                        continue;
                    }
                    let frame_type = (first >> 4) & 0x07;
                    let pkt_type = first & 0x0F;
                    let fourcc = &payload[1..5];
                    if fourcc != b"hvc1" {
                        continue;
                    }
                    if pkt_type == 0 {
                        // SequenceStart -> HEVCDecoderConfigurationRecord
                        video_track = Some(FlvTrack {
                            index: 0,
                            kind: StreamKind::Video,
                            codec: "hevc",
                            codec_id: codec_ids::HEVC,
                            extradata: payload[5..].to_vec(),
                            sample_rate: None,
                            channels: None,
                        });
                    } else if pkt_type == 1 && payload.len() > 8 {
                        let cts_ms = sign_extend_24(payload[5], payload[6], payload[7]);
                        let pts_us = dts_us + cts_ms * 1000;
                        max_pts_us = max_pts_us.max(pts_us);
                        raw_packets.push((
                            true,
                            pts_us,
                            dts_us,
                            frame_type == 1,
                            payload[8..].to_vec(),
                        ));
                    } else if pkt_type == 3 && payload.len() > 5 {
                        max_pts_us = max_pts_us.max(dts_us);
                        raw_packets.push((
                            true,
                            dts_us,
                            dts_us,
                            frame_type == 1,
                            payload[5..].to_vec(),
                        ));
                    }
                } else {
                    let frame_type = (first >> 4) & 0x0F;
                    let codec_id = first & 0x0F;
                    if codec_id == 7 && payload.len() >= 5 {
                        // AVC (H.264)
                        let avc_pkt_type = payload[1];
                        let cts_ms = sign_extend_24(payload[2], payload[3], payload[4]);
                        if avc_pkt_type == 0 {
                            video_track = Some(FlvTrack {
                                index: 0,
                                kind: StreamKind::Video,
                                codec: "h264",
                                codec_id: codec_ids::H264,
                                extradata: payload[5..].to_vec(),
                                sample_rate: None,
                                channels: None,
                            });
                        } else if avc_pkt_type == 1 && payload.len() > 5 {
                            let pts_us = dts_us + cts_ms * 1000;
                            max_pts_us = max_pts_us.max(pts_us);
                            raw_packets.push((
                                true,
                                pts_us,
                                dts_us,
                                frame_type == 1,
                                payload[5..].to_vec(),
                            ));
                        }
                    }
                }
            }
            // Audio tag
            8 => {
                let first = payload[0];
                let sound_format = (first >> 4) & 0x0F;
                if sound_format == 10 && payload.len() >= 2 {
                    // AAC
                    let aac_pkt_type = payload[1];
                    if aac_pkt_type == 0 {
                        let asc = payload[2..].to_vec();
                        let (sr, ch) = parse_aac_asc(&asc);
                        audio_track = Some(FlvTrack {
                            index: 0,
                            kind: StreamKind::Audio,
                            codec: "aac",
                            codec_id: codec_ids::AAC,
                            extradata: asc,
                            sample_rate: sr,
                            channels: ch,
                        });
                    } else if aac_pkt_type == 1 && payload.len() > 2 {
                        max_pts_us = max_pts_us.max(dts_us);
                        raw_packets.push((false, dts_us, dts_us, true, payload[2..].to_vec()));
                    }
                } else if sound_format == 2 && payload.len() > 1 {
                    // MP3
                    if audio_track.is_none() {
                        let sr = match (first >> 2) & 0x03 {
                            0 => Some(5512),
                            1 => Some(11025),
                            2 => Some(22050),
                            _ => Some(44100),
                        };
                        let ch = Some(if (first & 0x01) != 0 { 2 } else { 1 });
                        audio_track = Some(FlvTrack {
                            index: 0,
                            kind: StreamKind::Audio,
                            codec: "mp3",
                            codec_id: codec_ids::MP3,
                            extradata: Vec::new(),
                            sample_rate: sr,
                            channels: ch,
                        });
                    }
                    max_pts_us = max_pts_us.max(dts_us);
                    raw_packets.push((false, dts_us, dts_us, true, payload[1..].to_vec()));
                }
            }
            _ => {}
        }
    }

    let mut tracks = Vec::new();
    let video_idx = if let Some(mut v) = video_track {
        v.index = tracks.len();
        let idx = v.index;
        tracks.push(v);
        Some(idx)
    } else {
        None
    };
    let audio_idx = if let Some(mut a) = audio_track {
        a.index = tracks.len();
        let idx = a.index;
        tracks.push(a);
        Some(idx)
    } else {
        None
    };
    if tracks.is_empty() {
        return Err(ToolboxError::UnsupportedFormat {
            path: path.to_path_buf(),
            reason: "FLV 中未识别到支持的视频（H.264/HEVC）或音频（AAC/MP3）轨道".to_owned(),
        });
    }

    let mut packets = Vec::with_capacity(raw_packets.len());
    for (is_video, pts_us, dts_us, keyframe, data) in raw_packets {
        let Some(track_index) = (if is_video { video_idx } else { audio_idx }) else {
            continue;
        };
        packets.push(FlvPacket {
            track_index,
            pts_us,
            dts_us,
            keyframe,
            data,
        });
    }
    let duration_us = (max_pts_us > 0).then_some(max_pts_us);
    Ok(FlvMedia {
        tracks,
        packets,
        duration_us,
        file_size,
    })
}

/// 将 FLV 解析结果转换为统一 `MediaProbe`。
pub fn probe_flv(path: &Path) -> Result<MediaProbe, ToolboxError> {
    let flv = read_flv(path)?;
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
            width: None,
            height: None,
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
