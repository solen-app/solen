//! 原生音频容器无损写出器（用于精简 FFmpeg 未编入 muxer 的原生音频格式）：
//! - `.opus`：RFC 7845 标准 Ogg/Opus 封装（Ogg CRC32 + OpusHead + OpusTags + granule position）；
//! - `.flac`：RFC 9639 原生 FLAC 封装（`fLaC` + `STREAMINFO` + 可选 `VORBIS_COMMENT` + 原样帧）；
//! - `.mp3`：ID3v2.3 标签头 + 原样 MP3 帧；
//! - `.ac3` / `.eac3`：原样 AC-3 / E-AC-3 同步帧；
//! - 另提供 ADTS 剥头与 2 字节 AudioSpecificConfig 构造（供 TS / 裸 AAC 进 MP4/MOV 时无损去 ADTS 帧头）。

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::error::ToolboxError;
use crate::ffi::codec_ids;
use crate::types::AudioExportFormat;

/// 根据 FFmpeg `codec_id` 推荐无损提取的目标音频格式。
pub fn recommended_format_for_codec(codec_id: u32) -> AudioExportFormat {
    match codec_id {
        codec_ids::AAC | codec_ids::ALAC => AudioExportFormat::M4a,
        codec_ids::OPUS => AudioExportFormat::Opus,
        codec_ids::FLAC => AudioExportFormat::Flac,
        codec_ids::MP3 => AudioExportFormat::Mp3,
        codec_ids::AC3 => AudioExportFormat::Ac3,
        codec_ids::EAC3 => AudioExportFormat::Eac3,
        _ => AudioExportFormat::Mka,
    }
}

/// 校验所选导出格式与源音轨编码是否兼容，返回最终具体格式（解析 `Auto`）。
pub fn resolve_audio_export_format(
    codec_id: u32,
    codec_name: &str,
    requested: AudioExportFormat,
) -> Result<AudioExportFormat, ToolboxError> {
    let target = if requested == AudioExportFormat::Auto {
        recommended_format_for_codec(codec_id)
    } else {
        requested
    };
    let ok = match target {
        AudioExportFormat::Auto => unreachable!(),
        AudioExportFormat::Mka => true,
        AudioExportFormat::M4a => matches!(
            codec_id,
            codec_ids::AAC
                | codec_ids::ALAC
                | codec_ids::MP3
                | codec_ids::AC3
                | codec_ids::EAC3
                | codec_ids::OPUS
                | codec_ids::FLAC
        ),
        AudioExportFormat::Opus => codec_id == codec_ids::OPUS,
        AudioExportFormat::Flac => codec_id == codec_ids::FLAC,
        AudioExportFormat::Mp3 => codec_id == codec_ids::MP3,
        AudioExportFormat::Ac3 => codec_id == codec_ids::AC3,
        AudioExportFormat::Eac3 => codec_id == codec_ids::EAC3,
    };
    if !ok {
        return Err(ToolboxError::Incompatible(format!(
            "音轨编码 {codec_name} 无法无损封装为 .{}，建议改选自动格式或 .mka",
            target.extension().unwrap_or("mka")
        )));
    }
    Ok(target)
}

/// 若包数据带有合法单一 7/9 字节 ADTS 帧头，则剥离 ADTS 头并返回 `(裸 AAC 载荷, 2 字节 AudioSpecificConfig)`。
pub fn strip_adts_header(packet: &[u8]) -> Option<(&[u8], [u8; 2])> {
    if packet.len() < 7 || packet[0] != 0xFF || (packet[1] & 0xF0) != 0xF0 {
        return None;
    }
    if (packet[1] & 0x06) != 0 {
        return None;
    }
    let protection_absent = (packet[1] & 0x01) != 0;
    let header_len = if protection_absent { 7 } else { 9 };
    if packet.len() <= header_len {
        return None;
    }
    let frame_len = (((packet[3] & 0x03) as usize) << 11)
        | ((packet[4] as usize) << 3)
        | (((packet[5] >> 5) & 0x07) as usize);
    if frame_len != packet.len() {
        return None;
    }
    let profile = ((packet[2] >> 6) & 0x03) + 1; // AudioObjectType: AAC-LC = 2
    let sr_index = (packet[2] >> 2) & 0x0F;
    let channel_cfg = ((packet[2] & 0x01) << 2) | ((packet[3] >> 6) & 0x03);
    let b0 = (profile << 3) | (sr_index >> 1);
    let b1 = ((sr_index & 0x01) << 7) | (channel_cfg << 3);
    Some((&packet[header_len..], [b0, b1]))
}

/// 写出标准 RFC 7845 Ogg/Opus 文件（`.opus`）。
pub struct OggOpusWriter {
    writer: BufWriter<File>,
    serial: u32,
    seq: u32,
    granule: u64,
    packets_written: u64,
    /// 延迟一包缓冲，以便在 `finish` 时给最后一个真实音频包正确打上 `EOS (0x04)` 而不伪造空包。
    pending: Option<(Vec<u8>, u64)>,
}

impl OggOpusWriter {
    pub fn create(
        path: &Path,
        extradata: &[u8],
        channels: u8,
        sample_rate: u32,
        metadata: &BTreeMap<String, String>,
    ) -> Result<Self, ToolboxError> {
        let head = if extradata.len() >= 19 && &extradata[..8] == b"OpusHead" {
            extradata.to_vec()
        } else if channels == 0 || channels > 2 {
            return Err(ToolboxError::Incompatible(
                "多声道 Opus 音轨缺少原生 OpusHead 配置头，建议改用 .mka 容器导出".to_owned(),
            ));
        } else {
            let mut h = Vec::with_capacity(19);
            h.extend_from_slice(b"OpusHead");
            h.push(1); // version
            h.push(channels);
            h.extend_from_slice(&312u16.to_le_bytes()); // pre-skip
            h.extend_from_slice(&sample_rate.to_le_bytes());
            h.extend_from_slice(&0i16.to_le_bytes()); // output gain
            h.push(0); // channel mapping family 0 (仅 1/2 声道合法)
            h
        };
        let file = File::create(path).map_err(|e| ToolboxError::io("创建 Opus 文件", path, e))?;
        let mut this = Self {
            writer: BufWriter::new(file),
            serial: 0x534F_4C4E, // "SOLN"
            seq: 0,
            granule: 0,
            packets_written: 0,
            pending: None,
        };
        this.write_ogg_page(path, &head, true, false, 0)?;

        let tags = build_opus_tags(metadata);
        this.write_ogg_page(path, &tags, false, false, 0)?;
        Ok(this)
    }

    pub fn write_packet(
        &mut self,
        path: &Path,
        data: &[u8],
        duration_48k_samples: u64,
    ) -> Result<(), ToolboxError> {
        if data.is_empty() {
            return Ok(());
        }
        let samples = if duration_48k_samples > 0 {
            duration_48k_samples
        } else {
            opus_packet_samples_48k(data)
        };
        if let Some((prev_data, prev_samples)) = self.pending.replace((data.to_vec(), samples)) {
            self.granule = self.granule.saturating_add(prev_samples);
            self.write_ogg_page(path, &prev_data, false, false, self.granule)?;
            self.packets_written += 1;
        }
        Ok(())
    }

    pub fn finish(mut self, path: &Path) -> Result<u64, ToolboxError> {
        if let Some((last_data, last_samples)) = self.pending.take() {
            self.granule = self.granule.saturating_add(last_samples);
            self.write_ogg_page(path, &last_data, false, true, self.granule)?;
            self.packets_written += 1;
        } else {
            self.write_empty_eos_page(path)?;
        }
        self.writer
            .flush()
            .map_err(|e| ToolboxError::io("刷新 Opus 文件", path, e))?;
        Ok(self.packets_written)
    }

    fn write_empty_eos_page(&mut self, path: &Path) -> Result<(), ToolboxError> {
        let mut page = Vec::with_capacity(27);
        page.extend_from_slice(b"OggS");
        page.push(0);
        page.push(0x04); // EOS
        page.extend_from_slice(&self.granule.to_le_bytes());
        page.extend_from_slice(&self.serial.to_le_bytes());
        page.extend_from_slice(&self.seq.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes());
        page.push(0); // number_page_segments = 0
        let crc = ogg_crc32(&page);
        page[22..26].copy_from_slice(&crc.to_le_bytes());
        self.writer
            .write_all(&page)
            .map_err(|e| ToolboxError::io("写入 Opus 终止页", path, e))?;
        self.seq = self.seq.wrapping_add(1);
        Ok(())
    }

    fn write_ogg_page(
        &mut self,
        path: &Path,
        payload: &[u8],
        is_bos: bool,
        is_eos: bool,
        granule: u64,
    ) -> Result<(), ToolboxError> {
        let mut offset = 0usize;
        let mut continued = false;
        loop {
            let max_chunk = 255 * 255;
            let remaining = payload.len().saturating_sub(offset);
            let is_last_part = remaining < max_chunk;
            let chunk_len = if is_last_part { remaining } else { max_chunk };
            let chunk = &payload[offset..offset + chunk_len];

            let mut segments = Vec::new();
            let full = chunk.len() / 255;
            segments.resize(full, 255u8);
            if is_last_part {
                segments.push((chunk.len() % 255) as u8);
            }

            let mut flags = 0u8;
            if continued {
                flags |= 0x01;
            }
            if is_bos && !continued {
                flags |= 0x02;
            }
            if is_eos && is_last_part {
                flags |= 0x04;
            }

            let mut page = Vec::with_capacity(27 + segments.len() + chunk.len());
            page.extend_from_slice(b"OggS");
            page.push(0); // stream_structure_version
            page.push(flags);
            page.extend_from_slice(&if is_last_part { granule } else { u64::MAX }.to_le_bytes());
            page.extend_from_slice(&self.serial.to_le_bytes());
            page.extend_from_slice(&self.seq.to_le_bytes());
            page.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
            page.push(segments.len() as u8);
            page.extend_from_slice(&segments);
            page.extend_from_slice(chunk);

            let crc = ogg_crc32(&page);
            page[22..26].copy_from_slice(&crc.to_le_bytes());

            self.writer
                .write_all(&page)
                .map_err(|e| ToolboxError::io("写入 Opus 页面", path, e))?;
            self.seq = self.seq.wrapping_add(1);
            offset += chunk_len;
            continued = true;
            if is_last_part {
                break;
            }
        }
        Ok(())
    }
}

fn build_opus_tags(metadata: &BTreeMap<String, String>) -> Vec<u8> {
    let vendor = b"Solen Lossless Toolbox";
    let mut out = Vec::new();
    out.extend_from_slice(b"OpusTags");
    out.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    out.extend_from_slice(vendor);
    out.extend_from_slice(&(metadata.len() as u32).to_le_bytes());
    for (k, v) in metadata {
        let entry = format!("{}={}", k.to_ascii_uppercase(), v);
        let bytes = entry.as_bytes();
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(bytes);
    }
    out
}

/// 按 RFC 6716 TOC 字节估算单个 Opus 包在 48 kHz 下的采样数。
fn opus_packet_samples_48k(data: &[u8]) -> u64 {
    let Some(&toc) = data.first() else {
        return 960;
    };
    let config = (toc >> 3) & 0x1F;
    let frame_samples: u64 = match config {
        0 | 4 | 8 | 12 | 16 | 20 | 24 | 28 => {
            if config < 16 {
                480
            } else {
                120
            }
        }
        1 | 5 | 9 | 13 | 17 | 21 | 25 | 29 => {
            if config < 16 {
                960
            } else {
                240
            }
        }
        2 | 6 | 10 | 14 | 18 | 22 | 26 | 30 => {
            if config < 12 {
                1920
            } else {
                480
            }
        }
        _ => {
            if config < 12 {
                2880
            } else {
                960
            }
        }
    };
    let code = toc & 0x03;
    let frame_count: u64 = match code {
        0 => 1,
        1 | 2 => 2,
        _ => data.get(1).map_or(1, |b| u64::from(b & 0x3F).max(1)),
    };
    frame_samples * frame_count
}

/// 标准 Ogg CRC-32（多项式 `0x04C11DB7`，无反射，初值与终值均为 0）。
fn ogg_crc32(data: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &byte in data {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x04C1_1DB7;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// 写出原生 RFC 9639 FLAC 文件（`.flac`）。
pub struct RawFlacWriter {
    writer: BufWriter<File>,
    packets_written: u64,
}

impl RawFlacWriter {
    pub fn create(
        path: &Path,
        extradata: &[u8],
        metadata: &BTreeMap<String, String>,
    ) -> Result<Self, ToolboxError> {
        let streaminfo = if extradata.len() >= 34 {
            if extradata.starts_with(b"fLaC") && extradata.len() >= 42 {
                &extradata[8..42]
            } else {
                &extradata[..34]
            }
        } else {
            return Err(ToolboxError::Incompatible(
                "FLAC 音轨缺少有效的 STREAMINFO 头，请改用 .mka 容器导出".to_owned(),
            ));
        };
        let comment_block = if metadata.is_empty() {
            None
        } else {
            let mut comment = Vec::new();
            let vendor = b"Solen Lossless Toolbox";
            comment.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
            comment.extend_from_slice(vendor);
            comment.extend_from_slice(&(metadata.len() as u32).to_le_bytes());
            for (k, v) in metadata {
                let entry = format!("{}={}", k.to_ascii_uppercase(), v);
                let bytes = entry.as_bytes();
                comment.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                comment.extend_from_slice(bytes);
            }
            (comment.len() <= 0x00FF_FFFF).then_some(comment)
        };

        let file = File::create(path).map_err(|e| ToolboxError::io("创建 FLAC 文件", path, e))?;
        let mut writer = BufWriter::new(file);
        writer
            .write_all(b"fLaC")
            .map_err(|e| ToolboxError::io("写入 FLAC 魔数", path, e))?;
        let block_hdr = [
            if comment_block.is_some() { 0x00 } else { 0x80 },
            0x00,
            0x00,
            34,
        ];
        writer
            .write_all(&block_hdr)
            .and_then(|()| writer.write_all(streaminfo))
            .map_err(|e| ToolboxError::io("写入 FLAC STREAMINFO", path, e))?;
        if let Some(comment) = comment_block {
            let len = comment.len();
            let hdr = [
                0x84, // last block + VORBIS_COMMENT(4)
                ((len >> 16) & 0xFF) as u8,
                ((len >> 8) & 0xFF) as u8,
                (len & 0xFF) as u8,
            ];
            writer
                .write_all(&hdr)
                .and_then(|()| writer.write_all(&comment))
                .map_err(|e| ToolboxError::io("写入 FLAC 元数据", path, e))?;
        }
        Ok(Self {
            writer,
            packets_written: 0,
        })
    }

    pub fn write_packet(&mut self, path: &Path, data: &[u8]) -> Result<(), ToolboxError> {
        if data.is_empty() {
            return Ok(());
        }
        self.writer
            .write_all(data)
            .map_err(|e| ToolboxError::io("写入 FLAC 帧", path, e))?;
        self.packets_written += 1;
        Ok(())
    }

    pub fn finish(mut self, path: &Path) -> Result<u64, ToolboxError> {
        self.writer
            .flush()
            .map_err(|e| ToolboxError::io("刷新 FLAC 文件", path, e))?;
        Ok(self.packets_written)
    }
}

/// 写出原生裸帧音频（`.mp3` 带可选 ID3v2.3 头，`.ac3`/`.eac3` 原样同步帧）。
pub struct RawFrameAudioWriter {
    writer: BufWriter<File>,
    packets_written: u64,
}

impl RawFrameAudioWriter {
    pub fn create(
        path: &Path,
        write_id3: bool,
        metadata: &BTreeMap<String, String>,
    ) -> Result<Self, ToolboxError> {
        let file = File::create(path).map_err(|e| ToolboxError::io("创建音频文件", path, e))?;
        let mut writer = BufWriter::new(file);
        if write_id3 && !metadata.is_empty() {
            let id3 = build_id3v23(metadata);
            if !id3.is_empty() {
                writer
                    .write_all(&id3)
                    .map_err(|e| ToolboxError::io("写入 ID3 标签", path, e))?;
            }
        }
        Ok(Self {
            writer,
            packets_written: 0,
        })
    }

    pub fn write_packet(&mut self, path: &Path, data: &[u8]) -> Result<(), ToolboxError> {
        if data.is_empty() {
            return Ok(());
        }
        self.writer
            .write_all(data)
            .map_err(|e| ToolboxError::io("写入音频帧", path, e))?;
        self.packets_written += 1;
        Ok(())
    }

    pub fn finish(mut self, path: &Path) -> Result<u64, ToolboxError> {
        self.writer
            .flush()
            .map_err(|e| ToolboxError::io("刷新音频文件", path, e))?;
        Ok(self.packets_written)
    }
}

/// 构造标准 ID3v2.3 UTF-8 / UTF-16 文本帧（此处用 ID3v2.4 encoding=3 UTF-8，主流播放器均原生识别）。
fn build_id3v23(metadata: &BTreeMap<String, String>) -> Vec<u8> {
    let mut frames = Vec::new();
    for (k, v) in metadata {
        let frame_id: Option<&[u8; 4]> = match k.to_ascii_lowercase().as_str() {
            "title" => Some(b"TIT2"),
            "artist" => Some(b"TPE1"),
            "album" => Some(b"TALB"),
            "language" => Some(b"TLAN"),
            _ => None,
        };
        let Some(id) = frame_id else { continue };
        let payload_len = 1 + v.len();
        if payload_len > 0x0FFF_FFFF {
            continue;
        }
        frames.extend_from_slice(id);
        frames.extend_from_slice(&encode_syncsafe(payload_len as u32));
        frames.extend_from_slice(&[0x00, 0x00]); // flags
        frames.push(0x03); // UTF-8
        frames.extend_from_slice(v.as_bytes());
    }
    if frames.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(10 + frames.len());
    out.extend_from_slice(b"ID3");
    out.extend_from_slice(&[0x04, 0x00, 0x00]); // ID3v2.4.0
    out.extend_from_slice(&encode_syncsafe(frames.len() as u32));
    out.extend_from_slice(&frames);
    out
}

fn encode_syncsafe(val: u32) -> [u8; 4] {
    [
        ((val >> 21) & 0x7F) as u8,
        ((val >> 14) & 0x7F) as u8,
        ((val >> 7) & 0x7F) as u8,
        (val & 0x7F) as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_adts_header_and_builds_asc() {
        // 7-byte ADTS header + 4-byte payload = 11 bytes (aac_frame_length = 11 = 0x000B)
        // sync 0xFFF, MPEG-4, layer=0, protection_absent=1, AAC-LC(profile=1), 48kHz(idx=3), stereo(ch=2)
        let mut adts = vec![0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x7F, 0xFC];
        adts.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let (raw, asc) = strip_adts_header(&adts).expect("剥离 ADTS");
        assert_eq!(raw, &[0xDE, 0xAD, 0xBE, 0xEF]);
        let (sr, ch) = crate::flv::parse_aac_asc(&asc);
        assert_eq!(sr, Some(48000));
        assert_eq!(ch, Some(2));
        let mut wrong_len = adts.clone();
        wrong_len.push(0x00);
        assert!(strip_adts_header(&wrong_len).is_none());
    }

    #[test]
    fn computes_standard_ogg_crc32() {
        // 空页 CRC 应为确定值且非零
        let page = b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
        assert_ne!(ogg_crc32(page), 0);
    }
}
