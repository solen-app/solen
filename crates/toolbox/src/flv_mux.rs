//! HTTP-FLV 实时直播流增量解析与无损分段封装（纯 Safe Rust，复用 `ffi::OutputContext`）：
//! - 严格有界内存：拒绝超大 `data_offset`（> 64 KiB）与单 Tag 载荷上限（> 16 MiB），探测期队列设硬上限（256 帧 / 16 MiB），杜绝畸形流 OOM；
//! - 边收边无损写入目标容器（MP4 / MKV），零双倍磁盘占用，封尾毫秒级写出完整 trailer；
//! - 自动检测编码参数变更（视频 SPS/PPS/HEVC 配置或音频 ASC 变动）与时间戳大幅跳变，触发安全切段，绝不破坏已录内容；
//! - 每个分段从首个视频关键帧（IDR）起播并归一化单调递增时间戳，避免花屏与进度条错乱。

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

use hs_m3u8_ffmpeg_sys::{AV_PKT_FLAG_KEY, AVMEDIA_TYPE_AUDIO, AVMEDIA_TYPE_VIDEO, AVRational};

use crate::error::ToolboxError;
use crate::ffi::{
    CustomStreamSpec, MICROS_TB, MILLIS_TB, OutputContext, Packet, build_disposition, rescale_ts,
};
use crate::flv::{
    FLV_MAGIC, FlvTrack, parse_audio_frame, parse_audio_header, parse_video_frame,
    parse_video_seq_header,
};
use crate::types::{CancelToken, StreamKind, TargetContainer};

/// FLV 头部允许的最大 `data_offset`（64 KiB），防止恶意畸形流导致无限跳过或堆分配。
pub const MAX_LIVE_FLV_HEADER_OFFSET: usize = 64 * 1024;
/// 实时 FLV 单条 Tag 载荷最大允许字节数（8 MiB，小于 24 位 FLV DataSize 上限 16 MiB - 1），超出即拒绝防 OOM。
pub const MAX_LIVE_FLV_TAG_BYTES: usize = 8 * 1024 * 1024;
/// 探测阶段（等待音视频配置头齐备）最多暂存的媒体帧数量。
const MAX_PROBE_PACKETS: usize = 256;
/// 探测阶段最多暂存的字节总量（16 MiB）。
const MAX_PROBE_BYTES: usize = 16 * 1024 * 1024;
/// 触发自动切段的时间戳回退阈值（微秒，5 秒）。
const TIMESTAMP_BACKWARD_SPLIT_US: i64 = 5_000_000;
/// 触发自动切段的时间戳前跳阈值（微秒，60 秒）。
const TIMESTAMP_FORWARD_SPLIT_US: i64 = 60_000_000;

/// 解析后的单条 FLV Tag（不含 PreviousTagSize）。
#[derive(Debug, Clone)]
pub struct LiveFlvTag {
    pub tag_type: u8,
    pub dts_us: i64,
    pub payload: Vec<u8>,
}

/// FLV 头部标志位摘要。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveFlvHeader {
    pub has_video: bool,
    pub has_audio: bool,
    pub data_offset: usize,
}

#[derive(Debug)]
enum ParserState {
    Header,
    SkipExtra(usize),
    TagHeader,
    TagBody {
        tag_type: u8,
        dts_us: i64,
        data_size: usize,
    },
}

/// 增量字节流 FLV 解析器（流式喂入 HTTP chunk，逐条吐出 `LiveFlvTag`）。
#[derive(Debug)]
pub struct FlvStreamParser {
    state: ParserState,
    buf: VecDeque<u8>,
    header: Option<LiveFlvHeader>,
}

impl Default for FlvStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

impl FlvStreamParser {
    pub fn new() -> Self {
        Self {
            state: ParserState::Header,
            buf: VecDeque::with_capacity(8192),
            header: None,
        }
    }

    pub fn header(&self) -> Option<LiveFlvHeader> {
        self.header
    }

    /// 喂入网络读到的字节切片。
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend(bytes);
    }

    /// 尝试从当前缓冲中提取下一条完整 FLV Tag；数据不足返回 `Ok(None)`，畸形数据返回 `Err`。
    pub fn next_tag(&mut self) -> Result<Option<LiveFlvTag>, ToolboxError> {
        loop {
            match self.state {
                ParserState::Header => {
                    if self.buf.len() < 9 {
                        return Ok(None);
                    }
                    let mut hdr = [0u8; 9];
                    for byte in &mut hdr {
                        *byte = self.buf.pop_front().unwrap_or(0);
                    }
                    if &hdr[..3] != FLV_MAGIC || hdr[3] != 1 {
                        return Err(ToolboxError::InvalidInput(
                            "流头部不是有效的 FLV 版本 1 格式".to_owned(),
                        ));
                    }
                    let flags = hdr[4];
                    let has_audio = (flags & 0x04) != 0;
                    let has_video = (flags & 0x01) != 0;
                    let data_offset = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
                    if !(9..=MAX_LIVE_FLV_HEADER_OFFSET).contains(&data_offset) {
                        return Err(ToolboxError::InvalidInput(format!(
                            "FLV 头偏移量超出安全范围：{data_offset}"
                        )));
                    }
                    self.header = Some(LiveFlvHeader {
                        has_video,
                        has_audio,
                        data_offset,
                    });
                    let extra = data_offset - 9;
                    self.state = if extra > 0 {
                        ParserState::SkipExtra(extra)
                    } else {
                        ParserState::TagHeader
                    };
                }
                ParserState::SkipExtra(remaining) => {
                    let drop_now = remaining.min(self.buf.len());
                    self.buf.drain(..drop_now);
                    if drop_now < remaining {
                        self.state = ParserState::SkipExtra(remaining - drop_now);
                        return Ok(None);
                    }
                    self.state = ParserState::TagHeader;
                }
                ParserState::TagHeader => {
                    // 4 字节 PreviousTagSize + 11 字节 Tag Header = 15 字节
                    if self.buf.len() < 15 {
                        return Ok(None);
                    }
                    let mut head = [0u8; 15];
                    for byte in &mut head {
                        *byte = self.buf.pop_front().unwrap_or(0);
                    }
                    let tag_type = head[4] & 0x1F;
                    let data_size =
                        ((head[5] as usize) << 16) | ((head[6] as usize) << 8) | (head[7] as usize);
                    if data_size > MAX_LIVE_FLV_TAG_BYTES {
                        return Err(ToolboxError::InvalidInput(format!(
                            "FLV 单条标签超过安全上限（{data_size} 字节）"
                        )));
                    }
                    let ts_ms = (((head[11] as u32) << 24)
                        | ((head[8] as u32) << 16)
                        | ((head[9] as u32) << 8)
                        | (head[10] as u32)) as i64;
                    let dts_us = ts_ms.saturating_mul(1000);
                    self.state = ParserState::TagBody {
                        tag_type,
                        dts_us,
                        data_size,
                    };
                }
                ParserState::TagBody {
                    tag_type,
                    dts_us,
                    data_size,
                } => {
                    if self.buf.len() < data_size {
                        return Ok(None);
                    }
                    let mut payload = Vec::with_capacity(data_size);
                    for _ in 0..data_size {
                        payload.push(self.buf.pop_front().unwrap_or(0));
                    }
                    self.state = ParserState::TagHeader;
                    return Ok(Some(LiveFlvTag {
                        tag_type,
                        dts_us,
                        payload,
                    }));
                }
            }
        }
    }
}

/// 触发自动分段封尾的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveSplitReason {
    /// 视频或音频编码参数（SPS/PPS/HEVC config 或 AAC ASC）发生变化
    CodecChanged,
    /// 流时间戳大幅回退或前跳（编码器重启或切流）
    TimestampJump,
}

/// 喂入单条 FLV Tag 后的处理结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveTagAction {
    /// 正常消费（已暂存或已写入容器）
    Consumed,
    /// 当前分段须立即封尾固化，调用方随后应使用新分段写入器并重放本条 Tag
    SplitRequired(LiveSplitReason),
}

/// 成功封尾的分段摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedFlvSegment {
    pub path: PathBuf,
    pub duration_us: u64,
    pub bytes: u64,
    pub packet_count: u64,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
}

#[derive(Debug, Clone)]
struct PendingMediaPacket {
    kind: StreamKind,
    pts_us: i64,
    dts_us: i64,
    keyframe: bool,
    data: Vec<u8>,
}

struct ActiveStream {
    out_index: usize,
    out_tb: AVRational,
    last_dts: Option<i64>,
    seen_keyframe: bool,
}

/// 单个 HTTP-FLV 直播分段的无损流式封包器。
///
/// 写入期间使用独立的内部 `CancelToken`，确保即使主录制任务被停止/暂停，调用 [`Self::finish`] 时
/// `av_write_trailer` 仍可完整落盘不损坏分段容器。
pub struct FlvLiveSegmentWriter {
    output_path: PathBuf,
    container: TargetContainer,
    expect_video: bool,
    expect_audio: bool,
    video_track: Option<FlvTrack>,
    audio_track: Option<FlvTrack>,
    pending: Vec<PendingMediaPacket>,
    pending_bytes: usize,
    out: Option<OutputContext>,
    video_stream: Option<ActiveStream>,
    audio_stream: Option<ActiveStream>,
    base_dts_us: Option<i64>,
    last_raw_dts_us: Option<i64>,
    max_rel_us: i64,
    packet_count: u64,
}

impl FlvLiveSegmentWriter {
    /// 创建新的分段封包器，输出写入 `output_path`（通常为临时文件，封尾成功后由上层原子改名发布）。
    pub fn new(
        output_path: PathBuf,
        container: TargetContainer,
        expect_video: bool,
        expect_audio: bool,
    ) -> Self {
        Self {
            output_path,
            container,
            expect_video,
            expect_audio,
            video_track: None,
            audio_track: None,
            pending: Vec::new(),
            pending_bytes: 0,
            out: None,
            video_stream: None,
            audio_stream: None,
            base_dts_us: None,
            last_raw_dts_us: None,
            max_rel_us: 0,
            packet_count: 0,
        }
    }

    /// 继承已探测出的音视频轨道头创建新分段（用于时间戳跳变后立即开新段，无需等待源重发 Sequence Header）。
    pub fn with_tracks(
        output_path: PathBuf,
        container: TargetContainer,
        video_track: Option<FlvTrack>,
        audio_track: Option<FlvTrack>,
    ) -> Self {
        Self {
            output_path,
            container,
            expect_video: video_track.is_some(),
            expect_audio: audio_track.is_some(),
            video_track,
            audio_track,
            pending: Vec::new(),
            pending_bytes: 0,
            out: None,
            video_stream: None,
            audio_stream: None,
            base_dts_us: None,
            last_raw_dts_us: None,
            max_rel_us: 0,
            packet_count: 0,
        }
    }

    pub fn video_track(&self) -> Option<&FlvTrack> {
        self.video_track.as_ref()
    }

    pub fn audio_track(&self) -> Option<&FlvTrack> {
        self.audio_track.as_ref()
    }

    pub fn has_written_packets(&self) -> bool {
        self.packet_count > 0
    }

    pub fn recorded_duration_us(&self) -> u64 {
        u64::try_from(self.max_rel_us).unwrap_or(0)
    }

    pub fn output_path(&self) -> &Path {
        &self.output_path
    }

    /// 喂入一条解析出的 FLV Tag。
    pub fn push_tag(&mut self, tag: &LiveFlvTag) -> Result<LiveTagAction, ToolboxError> {
        if tag.payload.is_empty() || !matches!(tag.tag_type, 8 | 9) {
            return Ok(LiveTagAction::Consumed);
        }

        if tag.tag_type == 9 {
            if let Some(vt) = parse_video_seq_header(&tag.payload) {
                if let Some(existing) = &self.video_track {
                    if existing.codec_id != vt.codec_id || existing.extradata != vt.extradata {
                        if self.out.is_some() {
                            return Ok(LiveTagAction::SplitRequired(LiveSplitReason::CodecChanged));
                        }
                        self.video_track = Some(vt);
                    }
                } else if self.out.is_some() {
                    // 已开写容器后才新出现视频轨，必须切段重新写头
                    return Ok(LiveTagAction::SplitRequired(LiveSplitReason::CodecChanged));
                } else {
                    self.video_track = Some(vt);
                }
                self.maybe_open_output(false)?;
                return Ok(LiveTagAction::Consumed);
            }
            if let Some((pts_us, keyframe, slice)) = parse_video_frame(&tag.payload, tag.dts_us) {
                if self.check_timestamp_jump(tag.dts_us) {
                    return Ok(LiveTagAction::SplitRequired(LiveSplitReason::TimestampJump));
                }
                return self.handle_media_packet(PendingMediaPacket {
                    kind: StreamKind::Video,
                    pts_us,
                    dts_us: tag.dts_us,
                    keyframe,
                    data: slice.to_vec(),
                });
            }
            return Ok(LiveTagAction::Consumed);
        }

        // tag_type == 8 (Audio)
        if let Some(at) = parse_audio_header(&tag.payload, tag.payload.len()) {
            let is_mp3 = at.codec == "mp3";
            if let Some(existing) = &self.audio_track {
                if existing.codec_id != at.codec_id
                    || existing.extradata != at.extradata
                    || existing.sample_rate != at.sample_rate
                    || existing.channels != at.channels
                {
                    if self.out.is_some() {
                        return Ok(LiveTagAction::SplitRequired(LiveSplitReason::CodecChanged));
                    }
                    self.audio_track = Some(at);
                }
            } else if self.out.is_some() {
                return Ok(LiveTagAction::SplitRequired(LiveSplitReason::CodecChanged));
            } else {
                self.audio_track = Some(at);
            }
            self.maybe_open_output(false)?;
            if !is_mp3 {
                return Ok(LiveTagAction::Consumed);
            }
        }

        if let Some(slice) = parse_audio_frame(&tag.payload) {
            if self.check_timestamp_jump(tag.dts_us) {
                return Ok(LiveTagAction::SplitRequired(LiveSplitReason::TimestampJump));
            }
            return self.handle_media_packet(PendingMediaPacket {
                kind: StreamKind::Audio,
                pts_us: tag.dts_us,
                dts_us: tag.dts_us,
                keyframe: true,
                data: slice.to_vec(),
            });
        }

        Ok(LiveTagAction::Consumed)
    }

    fn check_timestamp_jump(&self, dts_us: i64) -> bool {
        if self.out.is_none() || self.packet_count == 0 {
            return false;
        }
        let Some(prev) = self.last_raw_dts_us else {
            return false;
        };
        let delta = dts_us.saturating_sub(prev);
        !(-TIMESTAMP_BACKWARD_SPLIT_US..=TIMESTAMP_FORWARD_SPLIT_US).contains(&delta)
    }

    fn handle_media_packet(
        &mut self,
        pkt: PendingMediaPacket,
    ) -> Result<LiveTagAction, ToolboxError> {
        if self.out.is_some() {
            self.write_media_packet(&pkt)?;
            return Ok(LiveTagAction::Consumed);
        }

        let pkt_len = pkt.data.len();
        let exceeds_budget = self.pending.len() >= MAX_PROBE_PACKETS
            || self.pending_bytes.saturating_add(pkt_len) > MAX_PROBE_BYTES;
        if exceeds_budget {
            self.maybe_open_output(true)?;
            if self.out.is_some() {
                self.write_media_packet(&pkt)?;
            }
            return Ok(LiveTagAction::Consumed);
        }

        self.pending_bytes = self.pending_bytes.saturating_add(pkt_len);
        self.pending.push(pkt);
        let force_open =
            self.pending.len() >= MAX_PROBE_PACKETS || self.pending_bytes >= MAX_PROBE_BYTES;
        self.maybe_open_output(force_open)?;
        Ok(LiveTagAction::Consumed)
    }

    fn ready_to_open(&self) -> bool {
        let video_ready = !self.expect_video || self.video_track.is_some();
        let audio_ready = !self.expect_audio || self.audio_track.is_some();
        (self.video_track.is_some() || self.audio_track.is_some()) && video_ready && audio_ready
    }

    fn maybe_open_output(&mut self, force: bool) -> Result<(), ToolboxError> {
        if self.out.is_some() {
            return Ok(());
        }
        if !self.ready_to_open()
            && !(force && (self.video_track.is_some() || self.audio_track.is_some()))
        {
            return Ok(());
        }
        let mut out = OutputContext::create(
            &self.output_path,
            self.container.ffmpeg_muxer(),
            CancelToken::new(),
        )?;
        let empty_meta = BTreeMap::new();
        let disp = build_disposition(true, false);

        if let Some(vt) = &self.video_track {
            let idx = out.add_custom_stream(CustomStreamSpec {
                codec_type: AVMEDIA_TYPE_VIDEO,
                codec_id: vt.codec_id,
                time_base: MILLIS_TB,
                extradata: &vt.extradata,
                width: vt.width,
                height: vt.height,
                sample_rate: None,
                channels: None,
                disposition: disp,
                metadata: &empty_meta,
            })?;
            self.video_stream = Some(ActiveStream {
                out_index: idx,
                out_tb: MILLIS_TB,
                last_dts: None,
                seen_keyframe: false,
            });
        }
        if let Some(at) = &self.audio_track {
            let idx = out.add_custom_stream(CustomStreamSpec {
                codec_type: AVMEDIA_TYPE_AUDIO,
                codec_id: at.codec_id,
                time_base: MILLIS_TB,
                extradata: &at.extradata,
                width: None,
                height: None,
                sample_rate: at.sample_rate,
                channels: at.channels,
                disposition: disp,
                metadata: &empty_meta,
            })?;
            self.audio_stream = Some(ActiveStream {
                out_index: idx,
                out_tb: MILLIS_TB,
                last_dts: None,
                seen_keyframe: true,
            });
        }

        out.write_header(self.container)?;
        if let Some(vs) = &mut self.video_stream {
            vs.out_tb = out.stream_time_base(vs.out_index).unwrap_or(MILLIS_TB);
        }
        if let Some(aus) = &mut self.audio_stream {
            aus.out_tb = out.stream_time_base(aus.out_index).unwrap_or(MILLIS_TB);
        }
        self.out = Some(out);

        let queued = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        for pkt in &queued {
            self.write_media_packet(pkt)?;
        }
        Ok(())
    }

    fn write_media_packet(&mut self, pkt: &PendingMediaPacket) -> Result<(), ToolboxError> {
        let has_target_stream = match pkt.kind {
            StreamKind::Video => self.video_stream.is_some(),
            StreamKind::Audio => self.audio_stream.is_some(),
            _ => false,
        };
        if !has_target_stream || self.out.is_none() {
            return Ok(());
        }

        // 有视频轨时，必须等首个视频关键帧再落盘，确保分段起播零花屏。
        if let Some(vs) = &mut self.video_stream
            && !vs.seen_keyframe
        {
            if pkt.kind == StreamKind::Video && pkt.keyframe {
                vs.seen_keyframe = true;
            } else {
                return Ok(());
            }
        }

        let base = *self.base_dts_us.get_or_insert(pkt.dts_us);
        let rel_dts_us = pkt.dts_us.saturating_sub(base).max(0);
        let rel_pts_us = pkt.pts_us.saturating_sub(base).max(rel_dts_us);
        self.last_raw_dts_us = Some(pkt.dts_us);
        self.max_rel_us = self.max_rel_us.max(rel_pts_us);

        let stream = match pkt.kind {
            StreamKind::Video => self.video_stream.as_mut(),
            StreamKind::Audio => self.audio_stream.as_mut(),
            _ => None,
        };
        let Some(stream) = stream else {
            return Ok(());
        };
        let Some(out) = self.out.as_mut() else {
            return Ok(());
        };

        let mut dts = rescale_ts(rel_dts_us, MICROS_TB, stream.out_tb);
        if let Some(prev) = stream.last_dts
            && dts <= prev
        {
            dts = prev.saturating_add(1);
        }
        stream.last_dts = Some(dts);
        let pts = rescale_ts(rel_pts_us, MICROS_TB, stream.out_tb).max(dts);

        let mut avpkt = Packet::from_bytes(&pkt.data)?;
        let raw = avpkt.raw_mut();
        raw.stream_index = stream.out_index as i32;
        raw.dts = dts;
        raw.pts = pts;
        raw.duration = 0;
        raw.flags = if pkt.keyframe { AV_PKT_FLAG_KEY } else { 0 };
        raw.pos = -1;
        out.write_packet(&mut avpkt)?;
        self.packet_count = self.packet_count.saturating_add(1);
        Ok(())
    }

    /// 安全封尾当前分段（写出容器 trailer 并落盘）；若未写出任何有效帧，删除临时文件并返回 `Ok(None)`。
    pub fn finish(mut self) -> Result<Option<FinishedFlvSegment>, ToolboxError> {
        if self.out.is_none() && !self.pending.is_empty() {
            self.maybe_open_output(true)?;
        }
        let video_codec = self.video_track.as_ref().map(|t| t.codec.to_owned());
        let audio_codec = self.audio_track.as_ref().map(|t| t.codec.to_owned());
        if let Some(out) = self.out.take() {
            out.finish()?;
        }
        if self.packet_count == 0 {
            let _ = std::fs::remove_file(&self.output_path);
            return Ok(None);
        }
        let bytes = std::fs::metadata(&self.output_path)
            .map(|m| m.len())
            .unwrap_or(0);
        if bytes == 0 {
            let _ = std::fs::remove_file(&self.output_path);
            return Ok(None);
        }
        Ok(Some(FinishedFlvSegment {
            path: self.output_path,
            duration_us: u64::try_from(self.max_rel_us).unwrap_or(0),
            bytes,
            packet_count: self.packet_count,
            video_codec,
            audio_codec,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::probe_media;

    /// 构造标准最小 H.264 AVCDecoderConfigurationRecord（Baseline 64x64 有效 SPS + PPS）。
    fn sample_avcc() -> Vec<u8> {
        // 合法 Baseline Profile SPS (64x64) + PPS
        let sps: &[u8] = &[
            0x67, 0x42, 0xC0, 0x0D, 0xD9, 0x01, 0x10, 0x40, 0x00, 0x00, 0x03, 0x00, 0x40, 0x00,
            0x00, 0x0C, 0x83, 0xC5, 0x0A, 0x92,
        ];
        let pps: &[u8] = &[0x68, 0xCE, 0x3C, 0x80];
        let mut avcc = vec![
            1,      // configurationVersion
            sps[1], // AVCProfileIndication
            sps[2], // profile_compatibility
            sps[3], // AVCLevelIndication
            0xFF,   // lengthSizeMinusOne = 3 (4 bytes)
            0xE1,   // numOfSequenceParameterSets = 1
        ];
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(sps);
        avcc.push(1); // numOfPictureParameterSets = 1
        avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(pps);
        avcc
    }

    fn build_flv_tag(tag_type: u8, ts_ms: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(15 + payload.len());
        out.extend_from_slice(&0u32.to_be_bytes()); // PreviousTagSize (ignored by parser)
        out.push(tag_type);
        let len = payload.len() as u32;
        out.push(((len >> 16) & 0xFF) as u8);
        out.push(((len >> 8) & 0xFF) as u8);
        out.push((len & 0xFF) as u8);
        out.push(((ts_ms >> 16) & 0xFF) as u8);
        out.push(((ts_ms >> 8) & 0xFF) as u8);
        out.push((ts_ms & 0xFF) as u8);
        out.push(((ts_ms >> 24) & 0xFF) as u8);
        out.extend_from_slice(&[0, 0, 0]); // StreamID
        out.extend_from_slice(payload);
        out
    }

    fn sample_flv_stream(avcc: &[u8], base_ts_ms: u32, frames: u32) -> Vec<u8> {
        let mut raw = Vec::new();
        // FLV header (video + audio, data_offset = 9)
        raw.extend_from_slice(&[b'F', b'L', b'V', 1, 0x05, 0, 0, 0, 9]);
        // Video seq header (AVC)
        let mut v_seq = vec![0x17, 0x00, 0, 0, 0];
        v_seq.extend_from_slice(avcc);
        raw.extend_from_slice(&build_flv_tag(9, base_ts_ms, &v_seq));
        // Audio seq header (AAC-LC 48kHz stereo: 0x11 0x90)
        raw.extend_from_slice(&build_flv_tag(8, base_ts_ms, &[0xAF, 0x00, 0x11, 0x90]));

        // 4-byte length-prefixed minimal IDR / P-slice NAL units + AAC silent payload
        let idr_nal: &[u8] = &[0x00, 0x00, 0x00, 0x05, 0x65, 0x88, 0x84, 0x21, 0xA0];
        let p_nal: &[u8] = &[0x00, 0x00, 0x00, 0x04, 0x41, 0x9A, 0x24, 0x6C];
        let aac_frame: &[u8] = &[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C];

        for i in 0..frames {
            let ts = base_ts_ms + i * 40;
            let mut v = vec![if i == 0 { 0x17 } else { 0x27 }, 0x01, 0, 0, 0];
            v.extend_from_slice(if i == 0 { idr_nal } else { p_nal });
            raw.extend_from_slice(&build_flv_tag(9, ts, &v));

            let mut a = vec![0xAF, 0x01];
            a.extend_from_slice(aac_frame);
            raw.extend_from_slice(&build_flv_tag(8, ts, &a));
        }
        raw
    }

    #[test]
    fn parser_rejects_oversized_header_and_oversized_tag_without_oom() {
        let mut parser = FlvStreamParser::new();
        parser.push(&[b'F', b'L', b'V', 1, 0x05, 0xFF, 0xFF, 0xFF, 0xFF]);
        assert!(parser.next_tag().is_err());

        // 单条 Tag DataSize = 9 MiB (0x900000) > MAX_LIVE_FLV_TAG_BYTES (8 MiB)，必须立即拒绝防 OOM
        let mut parser2 = FlvStreamParser::new();
        parser2.push(&[b'F', b'L', b'V', 1, 0x05, 0, 0, 0, 9]);
        parser2.push(&[0, 0, 0, 0, 18, 0x90, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0]);
        assert!(parser2.next_tag().is_err());

        // 非 FLV 魔数直接拒绝
        let mut bad = FlvStreamParser::new();
        bad.push(b"<html>bad");
        assert!(bad.next_tag().is_err());
    }

    #[test]
    fn streams_flv_to_mp4_and_mkv_and_splits_on_codec_or_timestamp_jump() {
        let dir = std::env::temp_dir().join(format!("solen-flv-mux-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let avcc1 = sample_avcc();
        let bytes = sample_flv_stream(&avcc1, 10_000, 10);

        for (ext, container) in [("mp4", TargetContainer::Mp4), ("mkv", TargetContainer::Mkv)] {
            let out_path = dir.join(format!("part-001.{ext}"));
            let mut parser = FlvStreamParser::new();
            // 故意按极小 7 字节碎片喂入验证增量状态机
            for chunk in bytes.chunks(7) {
                parser.push(chunk);
            }
            let mut writer = FlvLiveSegmentWriter::new(out_path.clone(), container, true, true);
            while let Some(tag) = parser.next_tag().unwrap() {
                assert_eq!(writer.push_tag(&tag).unwrap(), LiveTagAction::Consumed);
            }
            // 注入时间戳大幅回退，验证触发切段
            let jump_tag = LiveFlvTag {
                tag_type: 9,
                dts_us: 1_000_000, // 从 ~10.4s 回退到 1s
                payload: vec![
                    0x17, 0x01, 0, 0, 0, 0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0xA0,
                ],
            };
            assert_eq!(
                writer.push_tag(&jump_tag).unwrap(),
                LiveTagAction::SplitRequired(LiveSplitReason::TimestampJump)
            );
            // 注入变更的视频 Sequence Header，验证触发编码变更切段
            let mut changed_avcc = avcc1.clone();
            changed_avcc.push(0x00);
            let mut seq_payload = vec![0x17, 0x00, 0, 0, 0];
            seq_payload.extend_from_slice(&changed_avcc);
            let seq_tag = LiveFlvTag {
                tag_type: 9,
                dts_us: 10_500_000,
                payload: seq_payload,
            };
            assert_eq!(
                writer.push_tag(&seq_tag).unwrap(),
                LiveTagAction::SplitRequired(LiveSplitReason::CodecChanged)
            );

            let finished = writer.finish().unwrap().expect("应写出有效分段");
            assert!(finished.bytes > 0);
            assert!(finished.packet_count >= 18);
            assert_eq!(finished.video_codec.as_deref(), Some("h264"));
            assert_eq!(finished.audio_codec.as_deref(), Some("aac"));
            // 用 FFmpeg probe_media 回读校验封装完整可播
            let probed = probe_media(&finished.path).unwrap();
            assert_eq!(probed.tracks.len(), 2);
            assert!(probed.tracks.iter().any(|t| t.kind == StreamKind::Video));
            assert!(probed.tracks.iter().any(|t| t.kind == StreamKind::Audio));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codec_change_splits_even_when_container_opened_with_zero_packets() {
        let dir =
            std::env::temp_dir().join(format!("solen-flv-mux-zero-pkt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let avcc1 = sample_avcc();
        let out_path = dir.join("empty-split.mp4");
        let mut writer = FlvLiveSegmentWriter::new(out_path, TargetContainer::Mp4, true, true);

        // 先喂入初始视频与音频 Sequence Header（此时容器已打开，但尚未写入任何媒体帧，packet_count == 0）
        let mut vseq1 = vec![0x17, 0x00, 0, 0, 0];
        vseq1.extend_from_slice(&avcc1);
        assert_eq!(
            writer
                .push_tag(&LiveFlvTag {
                    tag_type: 9,
                    dts_us: 0,
                    payload: vseq1,
                })
                .unwrap(),
            LiveTagAction::Consumed
        );
        assert_eq!(
            writer
                .push_tag(&LiveFlvTag {
                    tag_type: 8,
                    dts_us: 0,
                    payload: vec![0xAF, 0x00, 0x11, 0x90],
                })
                .unwrap(),
            LiveTagAction::Consumed
        );

        // 尚未写出媒体包前就收到变更后的 AVCC，必须要求切段（确保新容器写入新 extradata）
        let mut avcc2 = avcc1;
        avcc2.push(0x00);
        let mut vseq2 = vec![0x17, 0x00, 0, 0, 0];
        vseq2.extend_from_slice(&avcc2);
        assert_eq!(
            writer
                .push_tag(&LiveFlvTag {
                    tag_type: 9,
                    dts_us: 40_000,
                    payload: vseq2,
                })
                .unwrap(),
            LiveTagAction::SplitRequired(LiveSplitReason::CodecChanged)
        );
        // 0 包分段 finish 应安全清理并返回 None
        assert!(writer.finish().unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
