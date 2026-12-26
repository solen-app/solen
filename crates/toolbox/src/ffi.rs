//! 静态链接 FFmpeg 9.1（`hs-m3u8-ffmpeg-sys`）的安全 RAII 封装。
//!
//! 本模块是 `solen-toolbox` 内唯一包含 `unsafe` 代码的位置，严格遵守：
//! - 只调用 `hs-m3u8-ffmpeg-sys` 经 bindgen 生成的绑定，不手写任何 `extern "C"` 签名；
//! - 所有 FFmpeg 堆对象均由 RAII 包装持有，`Drop` 中严格按「先关 FFmpeg 上下文，再释放中断回调状态」顺序释放；
//! - 每个 `unsafe` 块仅执行单一不安全操作并附完整 `SAFETY` 论证。

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::ptr::{self, NonNull};
use std::sync::Once;

use hs_m3u8_ffmpeg_sys::{
    self as sys, AV_DICT_IGNORE_SUFFIX, AV_DISPOSITION_DEFAULT, AV_DISPOSITION_FORCED,
    AV_INPUT_BUFFER_PADDING_SIZE, AV_LOG_QUIET, AV_NOPTS_VALUE, AV_PKT_FLAG_KEY, AV_ROUND_NEAR_INF,
    AV_ROUND_PASS_MINMAX, AVChapter, AVCodecContext, AVCodecParameters, AVDictionary,
    AVDictionaryEntry, AVERROR_EOF, AVERROR_EXIT, AVFormatContext, AVFrame, AVIO_FLAG_WRITE,
    AVIOInterruptCB, AVMEDIA_TYPE_ATTACHMENT, AVMEDIA_TYPE_AUDIO, AVMEDIA_TYPE_SUBTITLE,
    AVMEDIA_TYPE_VIDEO, AVPacket, AVRational, AVStream, av_dict_free, av_dict_get, av_dict_set,
    av_frame_alloc, av_frame_free, av_free, av_interleaved_write_frame, av_log_set_level,
    av_mallocz, av_new_packet, av_packet_alloc, av_packet_free, av_packet_unref,
    av_pix_fmt_desc_get_id, av_pix_fmt_desc_next, av_read_frame, av_rescale_q, av_rescale_q_rnd,
    av_strerror, av_write_trailer, avcodec_alloc_context3, avcodec_find_decoder,
    avcodec_free_context, avcodec_get_name, avcodec_open2, avcodec_parameters_copy,
    avcodec_parameters_to_context, avcodec_receive_frame, avcodec_send_packet,
    avformat_alloc_context, avformat_alloc_output_context2, avformat_close_input,
    avformat_find_stream_info, avformat_free_context, avformat_new_stream, avformat_open_input,
    avformat_write_header, avio_closep, avio_open2,
};

use crate::error::ToolboxError;
use crate::types::{CancelToken, ChapterInfo, DynamicRange, StreamKind, TargetContainer};

/// 平台无关的 FFmpeg `AVCodecID` `u32` 常量集合（屏蔽 Unix `u32` 与 Windows MSVC `i32` 枚举底层类型差异）。
pub mod codec_ids {
    use hs_m3u8_ffmpeg_sys as s;

    const fn to_u32(v: s::AVCodecID) -> u32 {
        (v as i64) as u32
    }

    pub const H264: u32 = to_u32(s::AV_CODEC_ID_H264);
    pub const HEVC: u32 = to_u32(s::AV_CODEC_ID_HEVC);
    pub const VP9: u32 = to_u32(s::AV_CODEC_ID_VP9);
    pub const AV1: u32 = to_u32(s::AV_CODEC_ID_AV1);
    pub const MPEG4: u32 = to_u32(s::AV_CODEC_ID_MPEG4);
    pub const MJPEG: u32 = to_u32(s::AV_CODEC_ID_MJPEG);
    pub const PNG: u32 = to_u32(s::AV_CODEC_ID_PNG);
    pub const AAC: u32 = to_u32(s::AV_CODEC_ID_AAC);
    pub const MP3: u32 = to_u32(s::AV_CODEC_ID_MP3);
    pub const AC3: u32 = to_u32(s::AV_CODEC_ID_AC3);
    pub const EAC3: u32 = to_u32(s::AV_CODEC_ID_EAC3);
    pub const OPUS: u32 = to_u32(s::AV_CODEC_ID_OPUS);
    pub const FLAC: u32 = to_u32(s::AV_CODEC_ID_FLAC);
    pub const VORBIS: u32 = to_u32(s::AV_CODEC_ID_VORBIS);
    pub const ALAC: u32 = to_u32(s::AV_CODEC_ID_ALAC);
    pub const SUBRIP: u32 = to_u32(s::AV_CODEC_ID_SUBRIP);
    pub const ASS: u32 = to_u32(s::AV_CODEC_ID_ASS);
    pub const SSA: u32 = to_u32(s::AV_CODEC_ID_SSA);
    pub const MOV_TEXT: u32 = to_u32(s::AV_CODEC_ID_MOV_TEXT);
    pub const WEBVTT: u32 = to_u32(s::AV_CODEC_ID_WEBVTT);
}

/// FFmpeg 头文件 `libavformat/avformat.h` 中定义的 `AV_DISPOSITION_ATTACHED_PIC = (1 << 10)`。
pub const AV_DISPOSITION_ATTACHED_PIC: c_int = 1 << 10;
/// FFmpeg 头文件 `libavformat/avformat.h` 中定义的 `AVFMT_NOFILE = 0x0001`。
const AVFMT_NOFILE: c_int = 0x0001;
/// FFmpeg 头文件 `libavutil/pixfmt.h` 色彩常量。
const AVCOL_PRI_BT2020: u32 = 9;
const AVCOL_TRC_SMPTE2084: u32 = 16;
const AVCOL_TRC_ARIB_STD_B67: u32 = 18;

/// 微秒时间基（1 / 1_000_000）。
pub const MICROS_TB: AVRational = AVRational {
    num: 1,
    den: 1_000_000,
};

/// 字幕毫秒时间基（1 / 1000）。
pub const MILLIS_TB: AVRational = AVRational { num: 1, den: 1000 };

/// 静默 FFmpeg 全局标准错误日志（一次初始化）。
pub fn init_quiet_logs() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        // SAFETY: `av_log_set_level` 仅修改全局日志级别整型值，无指针生命周期要求。
        unsafe { av_log_set_level(AV_LOG_QUIET) };
    });
}

/// 将 FFmpeg 错误码格式化为可读字符串。
pub fn ffmpeg_error_string(code: c_int) -> String {
    let mut buf = [0 as c_char; 128];
    // SAFETY: `buf` 指向有效可写 128 字节数组，`av_strerror` 始终以 NUL 结尾且不越界写入。
    let rc = unsafe { av_strerror(code, buf.as_mut_ptr(), buf.len()) };
    if rc == 0 {
        // SAFETY: `av_strerror` 成功返回 0 后 `buf` 中必含 NUL 结尾的 C 字符串。
        let cstr = unsafe { CStr::from_ptr(buf.as_ptr()) };
        cstr.to_string_lossy().into_owned()
    } else {
        format!("FFmpeg error code {code}")
    }
}

/// 将 FFmpeg 调用返回值转为 `ToolboxError`（中断回调命中时映射为 `Cancelled`）。
fn map_ff_err(action: &'static str, code: c_int, cancel: &CancelToken) -> ToolboxError {
    if code == AVERROR_EXIT || cancel.is_cancelled() {
        ToolboxError::Cancelled
    } else {
        ToolboxError::Ffmpeg {
            action,
            code,
            message: ffmpeg_error_string(code),
        }
    }
}

/// 路径转 CString（FFmpeg 本地文件协议要求 UTF-8 无 NUL 字节）。
fn path_to_cstring(path: &Path) -> Result<CString, ToolboxError> {
    let s = path.to_str().ok_or_else(|| ToolboxError::InvalidPath {
        path: path.to_path_buf(),
        reason: "路径不是有效的 UTF-8 编码".to_owned(),
    })?;
    CString::new(s).map_err(|_| ToolboxError::InvalidPath {
        path: path.to_path_buf(),
        reason: "路径包含非法 NUL 字符".to_owned(),
    })
}

/// FFmpeg `AVIOInterruptCB` 回调桥接状态；由调用方上下文持有并在关闭 FFmpeg 上下文之后才释放。
struct InterruptState {
    cancel: CancelToken,
}

/// C 回调入口：读取 `InterruptState` 中的取消标志，绝不 panic。
unsafe extern "C" fn interrupt_callback(opaque: *mut c_void) -> c_int {
    if opaque.is_null() {
        return 0;
    }
    // SAFETY: `opaque` 由 `Box::into_raw` 创建，在持有该回调的 FFmpeg 上下文关闭之前一直有效且不被可变借用。
    let state = unsafe { &*(opaque as *const InterruptState) };
    if state.cancel.is_cancelled() { 1 } else { 0 }
}

/// 将 `AVDictionary` 全部键值读取为有序 `BTreeMap`。
pub(crate) fn read_dict(dict: *const AVDictionary) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if dict.is_null() {
        return out;
    }
    let empty = c"";
    let mut prev: *const AVDictionaryEntry = ptr::null();
    loop {
        // SAFETY: `dict` 非空且由调用方保证有效；`empty` 是静态 NUL 结尾字面量；`prev` 为上一次返回的有效项或空指针。
        let entry = unsafe { av_dict_get(dict, empty.as_ptr(), prev, AV_DICT_IGNORE_SUFFIX) };
        if entry.is_null() {
            break;
        }
        // SAFETY: `entry` 非空且指向 `dict` 内部有效的 `AVDictionaryEntry`。
        let entry_ref = unsafe { &*entry };
        if !entry_ref.key.is_null() && !entry_ref.value.is_null() {
            // SAFETY: FFmpeg 保证字典条目的 key 指针指向有效的 NUL 结尾 C 字符串。
            let key = unsafe { CStr::from_ptr(entry_ref.key) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: FFmpeg 保证字典条目的 value 指针指向有效的 NUL 结尾 C 字符串。
            let val = unsafe { CStr::from_ptr(entry_ref.value) }
                .to_string_lossy()
                .into_owned();
            out.insert(key, val);
        }
        prev = entry;
    }
    out
}

/// 向 `AVDictionary` 写入单个键值对。
pub(crate) fn dict_set(
    dict: *mut *mut AVDictionary,
    key: &str,
    value: &str,
) -> Result<(), ToolboxError> {
    let ckey = CString::new(key)
        .map_err(|_| ToolboxError::InvalidInput(format!("元数据键含非法 NUL 字符：{key}")))?;
    let cval = CString::new(value)
        .map_err(|_| ToolboxError::InvalidInput(format!("元数据值含非法 NUL 字符：{key}")))?;
    // SAFETY: `dict` 为有效的 `AVDictionary` 二级指针，键值均为有效 C 字符串。
    let rc = unsafe { av_dict_set(dict, ckey.as_ptr(), cval.as_ptr(), 0) };
    if rc < 0 {
        return Err(ToolboxError::Ffmpeg {
            action: "设置元数据",
            code: rc,
            message: ffmpeg_error_string(rc),
        });
    }
    Ok(())
}

/// 查询 FFmpeg 编码规范名称。
pub fn codec_name(codec_id: u32) -> String {
    // SAFETY: `avcodec_get_name` 对任意整数 `AVCodecID` 均安全返回静态 NUL 结尾字符串（未知时返回 `"none"`）。
    let ptr = unsafe { avcodec_get_name(codec_id as sys::AVCodecID) };
    if ptr.is_null() {
        return "unknown".to_owned();
    }
    // SAFETY: `avcodec_get_name` 返回的指针指向静态只读 C 字符串。
    let cstr = unsafe { CStr::from_ptr(ptr) };
    cstr.to_string_lossy().into_owned()
}

/// 查询像素格式名称（通过 `av_pix_fmt_desc_next` 遍历）。
pub fn pixel_format_name(fmt: c_int) -> Option<String> {
    if fmt < 0 {
        return None;
    }
    let mut desc = ptr::null();
    loop {
        // SAFETY: `av_pix_fmt_desc_next` 接受空指针或上一次返回的静态描述符指针。
        desc = unsafe { av_pix_fmt_desc_next(desc) };
        if desc.is_null() {
            return None;
        }
        // SAFETY: `desc` 非空且指向静态像素格式描述符。
        let id = unsafe { av_pix_fmt_desc_get_id(desc) };
        if id == fmt {
            // SAFETY: `desc` 指向有效静态 `AVPixFmtDescriptor`。
            let name_ptr = unsafe { (*desc).name };
            if name_ptr.is_null() {
                return None;
            }
            // SAFETY: 描述符的 `name` 字段为静态 NUL 结尾字符串。
            let name = unsafe { CStr::from_ptr(name_ptr) };
            return Some(name.to_string_lossy().into_owned());
        }
    }
}

/// 按源时间基将时间戳安全换算到目标时间基（保留 `AV_NOPTS_VALUE`）。
pub fn rescale_ts(ts: i64, src: AVRational, dst: AVRational) -> i64 {
    if ts == AV_NOPTS_VALUE || src.den == 0 || dst.den == 0 {
        return AV_NOPTS_VALUE;
    }
    let flags = AV_ROUND_NEAR_INF | AV_ROUND_PASS_MINMAX;
    // SAFETY: 纯数值比例换算函数，不访问任何指针。
    unsafe { av_rescale_q_rnd(ts, src, dst, flags) }
}

/// 按时间基换算时长（非负数值）。
pub fn rescale_duration(dur: i64, src: AVRational, dst: AVRational) -> i64 {
    if dur <= 0 || src.den == 0 || dst.den == 0 {
        return 0;
    }
    // SAFETY: 纯数值比例换算函数，不访问任何指针。
    unsafe { av_rescale_q(dur, src, dst) }
}

/// 提取的流基础描述（供上层探测、兼容性预检与复制使用）。
#[derive(Debug, Clone)]
pub struct StreamSnapshot {
    pub index: usize,
    pub kind: StreamKind,
    pub codec_id: u32,
    pub codec_name: String,
    pub time_base: AVRational,
    pub duration_us: Option<i64>,
    pub disposition: c_int,
    pub is_attached_pic: bool,
    pub metadata: BTreeMap<String, String>,
    pub bitrate: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate_milli: Option<u32>,
    pub pixel_format: Option<String>,
    pub dynamic_range: Option<DynamicRange>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub extradata: Vec<u8>,
    pub attached_pic_bytes: Option<Vec<u8>>,
}

/// 已提取的封面图片数据（用于跨容器无损搬运）。
#[derive(Debug, Clone)]
pub struct ExtractedCover {
    pub stream_index: usize,
    pub codec_id: u32,
    pub mime_type: String,
    pub filename: String,
    pub bytes: Vec<u8>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// 安全封装的 `AVPacket`。
pub struct Packet {
    raw: NonNull<AVPacket>,
}

impl Packet {
    pub fn new() -> Result<Self, ToolboxError> {
        // SAFETY: `av_packet_alloc` 分配并初始化一个空 `AVPacket`。
        let ptr = unsafe { av_packet_alloc() };
        let raw = NonNull::new(ptr).ok_or_else(|| ToolboxError::Ffmpeg {
            action: "分配数据包",
            code: -12,
            message: "无法分配 AVPacket".to_owned(),
        })?;
        Ok(Self { raw })
    }

    pub fn from_bytes(data: &[u8]) -> Result<Self, ToolboxError> {
        let pkt = Self::new()?;
        let len = c_int::try_from(data.len())
            .map_err(|_| ToolboxError::InvalidInput("数据包长度超出限制".to_owned()))?;
        // SAFETY: `pkt.raw` 为有效空包指针，`av_new_packet` 按 `len` 分配缓冲区并设置 `data`/`size`。
        let rc = unsafe { av_new_packet(pkt.raw.as_ptr(), len) };
        if rc < 0 {
            return Err(ToolboxError::Ffmpeg {
                action: "分配数据包载荷",
                code: rc,
                message: ffmpeg_error_string(rc),
            });
        }
        if !data.is_empty() {
            let dst = pkt.raw_ref().data;
            // SAFETY: `dst` 与 `data` 不重叠且各自有效至少 `data.len()` 字节。
            unsafe { ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len()) };
        }
        Ok(pkt)
    }

    pub fn as_ptr(&self) -> *const AVPacket {
        self.raw.as_ptr()
    }

    pub fn as_mut_ptr(&mut self) -> *mut AVPacket {
        self.raw.as_ptr()
    }

    pub fn raw_ref(&self) -> &AVPacket {
        // SAFETY: `self.raw` 始终指向当前 `Packet` 独占持有的有效 `AVPacket`。
        unsafe { self.raw.as_ref() }
    }

    pub fn raw_mut(&mut self) -> &mut AVPacket {
        // SAFETY: `self.raw` 始终指向当前 `Packet` 独占持有的有效 `AVPacket`。
        unsafe { self.raw.as_mut() }
    }

    pub fn data(&self) -> &[u8] {
        let p = self.raw_ref();
        if p.data.is_null() || p.size <= 0 {
            return &[];
        }
        // SAFETY: 当 `size > 0` 且 `data` 非空时，`AVPacket` 保证 `[data .. data + size]` 可读。
        unsafe { std::slice::from_raw_parts(p.data, p.size as usize) }
    }

    pub fn stream_index(&self) -> Option<usize> {
        usize::try_from(self.raw_ref().stream_index).ok()
    }

    pub fn is_keyframe(&self) -> bool {
        (self.raw_ref().flags & AV_PKT_FLAG_KEY) != 0
    }

    pub fn unref(&mut self) {
        // SAFETY: `self.raw` 指向有效的 `AVPacket`。
        unsafe { av_packet_unref(self.raw.as_ptr()) };
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        let mut ptr = self.raw.as_ptr();
        // SAFETY: `ptr` 由 `av_packet_alloc` 分配且仅在 `Drop` 中释放一次。
        unsafe { av_packet_free(&mut ptr) };
    }
}

/// 安全封装的 FFmpeg 输入上下文（`AVFormatContext`）。
pub struct InputContext {
    ctx: NonNull<AVFormatContext>,
    interrupt_state: *mut InterruptState,
    cancel: CancelToken,
}

impl InputContext {
    /// 打开本地媒体文件并探测完整流信息。
    pub fn open(path: &Path, cancel: CancelToken) -> Result<Self, ToolboxError> {
        init_quiet_logs();
        if cancel.is_cancelled() {
            return Err(ToolboxError::Cancelled);
        }
        let cpath = path_to_cstring(path)?;
        // SAFETY: `avformat_alloc_context` 分配新的 `AVFormatContext`。
        let raw_ctx = unsafe { avformat_alloc_context() };
        if raw_ctx.is_null() {
            return Err(ToolboxError::Ffmpeg {
                action: "分配输入上下文",
                code: -12,
                message: "无法分配 AVFormatContext".to_owned(),
            });
        }
        let interrupt_state = Box::into_raw(Box::new(InterruptState {
            cancel: cancel.clone(),
        }));
        // SAFETY: `raw_ctx` 刚分配且尚未移交 FFmpeg，此处设置中断回调安全有效。
        unsafe {
            (*raw_ctx).interrupt_callback = AVIOInterruptCB {
                callback: Some(interrupt_callback),
                opaque: interrupt_state as *mut c_void,
            };
        }

        let mut ctx_ptr = raw_ctx;
        // SAFETY: `ctx_ptr` 指向预分配的 `AVFormatContext`，`cpath` 为有效 C 路径；失败时 FFmpeg 自行释放并置空 `ctx_ptr`。
        let rc = unsafe {
            avformat_open_input(&mut ctx_ptr, cpath.as_ptr(), ptr::null(), ptr::null_mut())
        };
        if rc < 0 {
            if !ctx_ptr.is_null() {
                // SAFETY: 兜底确保失败时不泄漏上下文。
                unsafe { avformat_free_context(ctx_ptr) };
            }
            // SAFETY: FFmpeg 上下文已释放，此处安全回收 `interrupt_state`。
            let _ = unsafe { Box::from_raw(interrupt_state) };
            return Err(map_ff_err("打开输入文件", rc, &cancel));
        }

        let Some(ctx) = NonNull::new(ctx_ptr) else {
            // SAFETY: `ctx_ptr` 为空说明无活跃回调，安全回收 `interrupt_state`。
            let _ = unsafe { Box::from_raw(interrupt_state) };
            return Err(ToolboxError::Ffmpeg {
                action: "打开输入文件",
                code: -1,
                message: "FFmpeg 返回空输入上下文".to_owned(),
            });
        };

        let guard = Self {
            ctx,
            interrupt_state,
            cancel: cancel.clone(),
        };
        // SAFETY: `guard.ctx` 已由 `avformat_open_input` 成功打开，此处探测流信息。
        let info_rc = unsafe { avformat_find_stream_info(guard.ctx.as_ptr(), ptr::null_mut()) };
        if info_rc < 0 {
            return Err(map_ff_err("探测媒体流信息", info_rc, &cancel));
        }
        Ok(guard)
    }

    fn as_ref(&self) -> &AVFormatContext {
        // SAFETY: `self.ctx` 在整个 `InputContext` 生命周期内有效。
        unsafe { self.ctx.as_ref() }
    }

    pub fn format_name(&self) -> String {
        let ifmt = self.as_ref().iformat;
        if ifmt.is_null() {
            return "unknown".to_owned();
        }
        // SAFETY: `ifmt` 指向 FFmpeg 静态只读 `AVInputFormat`。
        let name_ptr = unsafe { (*ifmt).name };
        if name_ptr.is_null() {
            return "unknown".to_owned();
        }
        // SAFETY: `AVInputFormat::name` 为静态 NUL 结尾字符串。
        let s = unsafe { CStr::from_ptr(name_ptr) }
            .to_string_lossy()
            .into_owned();
        // FFmpeg `mov,mp4,m4a,3gp,3g2,mj2` 取简明代表名
        if s.contains("matroska") {
            "matroska".to_owned()
        } else if s.contains("mp4") || s.contains("mov") {
            "mp4".to_owned()
        } else {
            s.split(',').next().unwrap_or(&s).to_owned()
        }
    }

    pub fn format_long_name(&self) -> String {
        let ifmt = self.as_ref().iformat;
        if ifmt.is_null() {
            return "Unknown".to_owned();
        }
        // SAFETY: `ifmt` 指向静态只读 `AVInputFormat`。
        let name_ptr = unsafe { (*ifmt).long_name };
        if name_ptr.is_null() {
            return self.format_name();
        }
        // SAFETY: `AVInputFormat::long_name` 为静态 NUL 结尾字符串。
        unsafe { CStr::from_ptr(name_ptr) }
            .to_string_lossy()
            .into_owned()
    }

    pub fn duration_us(&self) -> Option<i64> {
        let dur = self.as_ref().duration;
        (dur != AV_NOPTS_VALUE && dur > 0).then_some(dur)
    }

    pub fn bitrate(&self) -> Option<u64> {
        let br = self.as_ref().bit_rate;
        (br > 0).then_some(br as u64)
    }

    pub fn metadata(&self) -> BTreeMap<String, String> {
        read_dict(self.as_ref().metadata)
    }

    pub fn stream_count(&self) -> usize {
        self.as_ref().nb_streams as usize
    }

    pub fn raw_stream(&self, index: usize) -> Option<*const AVStream> {
        let count = self.stream_count();
        if index >= count {
            return None;
        }
        let streams = self.as_ref().streams;
        if streams.is_null() {
            return None;
        }
        // SAFETY: `index < nb_streams` 且 `streams` 为 FFmpeg 分配的 `nb_streams` 长度指针数组。
        let slot = unsafe { streams.add(index) };
        // SAFETY: `slot` 指向 `streams` 数组内合法槽位。
        let stream_ptr = unsafe { *slot };
        (!stream_ptr.is_null()).then_some(stream_ptr as *const AVStream)
    }

    pub fn raw_codecpar(&self, index: usize) -> Option<*const AVCodecParameters> {
        let stream_ptr = self.raw_stream(index)?;
        // SAFETY: `stream_ptr` 指向有效 `AVStream`。
        let par = unsafe { (*stream_ptr).codecpar };
        (!par.is_null()).then_some(par as *const AVCodecParameters)
    }

    pub fn stream_time_base(&self, index: usize) -> Option<AVRational> {
        let stream_ptr = self.raw_stream(index)?;
        // SAFETY: `stream_ptr` 指向有效 `AVStream`。
        Some(unsafe { (*stream_ptr).time_base })
    }

    /// 读取全部章节信息。
    pub fn chapters(&self) -> Vec<ChapterInfo> {
        let ctx = self.as_ref();
        let count = ctx.nb_chapters as usize;
        if count == 0 || ctx.chapters.is_null() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            // SAFETY: `i < nb_chapters` 且 `chapters` 为有效指针数组。
            let slot = unsafe { ctx.chapters.add(i) };
            // SAFETY: `slot` 指向 `chapters` 数组中有效指针槽位。
            let ch_ptr = unsafe { *slot };
            if ch_ptr.is_null() {
                continue;
            }
            // SAFETY: `ch_ptr` 指向有效 `AVChapter`。
            let ch = unsafe { &*ch_ptr };
            let start_us = rescale_ts(ch.start, ch.time_base, MICROS_TB);
            let end_us = rescale_ts(ch.end, ch.time_base, MICROS_TB);
            let meta = read_dict(ch.metadata);
            let title = meta
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("title"))
                .map(|(_, v)| v.clone());
            out.push(ChapterInfo {
                id: ch.id,
                start_us: if start_us == AV_NOPTS_VALUE {
                    0
                } else {
                    start_us
                },
                end_us: if end_us == AV_NOPTS_VALUE { 0 } else { end_us },
                title,
            });
        }
        out
    }

    /// 读取全部流快照。
    pub fn streams(&self) -> Vec<StreamSnapshot> {
        let mut out = Vec::with_capacity(self.stream_count());
        for i in 0..self.stream_count() {
            if let Some(snap) = self.inspect_stream(i) {
                out.push(snap);
            }
        }
        out
    }

    fn inspect_stream(&self, index: usize) -> Option<StreamSnapshot> {
        let stream_ptr = self.raw_stream(index)?;
        // SAFETY: `stream_ptr` 指向有效 `AVStream`。
        let st = unsafe { &*stream_ptr };
        if st.codecpar.is_null() {
            return None;
        }
        // SAFETY: `st.codecpar` 非空且由 FFmpeg 维护。
        let par = unsafe { &*st.codecpar };
        let kind = match par.codec_type {
            AVMEDIA_TYPE_VIDEO => StreamKind::Video,
            AVMEDIA_TYPE_AUDIO => StreamKind::Audio,
            AVMEDIA_TYPE_SUBTITLE => StreamKind::Subtitle,
            AVMEDIA_TYPE_ATTACHMENT => StreamKind::Attachment,
            _ => return None,
        };
        let is_attached_pic = (st.disposition & AV_DISPOSITION_ATTACHED_PIC) != 0;
        let duration_us = if st.duration != AV_NOPTS_VALUE && st.duration > 0 {
            Some(rescale_duration(st.duration, st.time_base, MICROS_TB))
        } else {
            None
        };
        let frame_rate_milli = if kind == StreamKind::Video && !is_attached_pic {
            let fr = if st.avg_frame_rate.num > 0 && st.avg_frame_rate.den > 0 {
                st.avg_frame_rate
            } else {
                st.r_frame_rate
            };
            if fr.num > 0 && fr.den > 0 {
                let milli = (i64::from(fr.num) * 1000 + i64::from(fr.den) / 2) / i64::from(fr.den);
                u32::try_from(milli).ok().filter(|&v| v > 0)
            } else {
                None
            }
        } else {
            None
        };
        let dynamic_range = if kind == StreamKind::Video && !is_attached_pic {
            let trc = i64::from(par.color_trc) as u32;
            let pri = i64::from(par.color_primaries) as u32;
            Some(if trc == AVCOL_TRC_SMPTE2084 {
                DynamicRange::Hdr10
            } else if trc == AVCOL_TRC_ARIB_STD_B67 {
                DynamicRange::Hlg
            } else if pri == AVCOL_PRI_BT2020 {
                DynamicRange::HdrOther
            } else {
                DynamicRange::Sdr
            })
        } else {
            None
        };
        let extradata = if !par.extradata.is_null() && par.extradata_size > 0 {
            // SAFETY: `par.extradata` 非空且至少包含 `par.extradata_size` 字节可读数据。
            unsafe { std::slice::from_raw_parts(par.extradata, par.extradata_size as usize) }
                .to_vec()
        } else {
            Vec::new()
        };
        let attached_pic_bytes = if is_attached_pic
            && !st.attached_pic.data.is_null()
            && st.attached_pic.size > 0
        {
            // SAFETY: `attached_pic.data` 非空且至少包含 `attached_pic.size` 字节可读数据。
            Some(
                unsafe {
                    std::slice::from_raw_parts(st.attached_pic.data, st.attached_pic.size as usize)
                }
                .to_vec(),
            )
        } else {
            None
        };

        let cid = i64::from(par.codec_id) as u32;
        Some(StreamSnapshot {
            index,
            kind,
            codec_id: cid,
            codec_name: codec_name(cid),
            time_base: st.time_base,
            duration_us,
            disposition: st.disposition,
            is_attached_pic,
            metadata: read_dict(st.metadata),
            bitrate: (par.bit_rate > 0).then_some(par.bit_rate as u64),
            width: (par.width > 0).then_some(par.width as u32),
            height: (par.height > 0).then_some(par.height as u32),
            frame_rate_milli,
            pixel_format: if kind == StreamKind::Video && !is_attached_pic {
                pixel_format_name(par.format)
            } else {
                None
            },
            dynamic_range,
            sample_rate: (par.sample_rate > 0).then_some(par.sample_rate as u32),
            channels: (par.ch_layout.nb_channels > 0).then_some(par.ch_layout.nb_channels as u32),
            extradata,
            attached_pic_bytes,
        })
    }

    /// 提取全部封面图片（同时支持 MP4/MOV `attached_pic` 与 Matroska 图片 `attachment`）。
    pub fn extract_covers(&self) -> Vec<ExtractedCover> {
        let mut covers = Vec::new();
        for snap in self.streams() {
            if snap.is_attached_pic
                && let Some(bytes) = snap.attached_pic_bytes
                && !bytes.is_empty()
            {
                let (mime, filename, codec_id) = cover_codec_meta(snap.codec_id, &bytes);
                let (w, h) = snap
                    .width
                    .zip(snap.height)
                    .or_else(|| parse_image_dimensions(&bytes))
                    .map_or((None, None), |(w, h)| (Some(w), Some(h)));
                covers.push(ExtractedCover {
                    stream_index: snap.index,
                    codec_id,
                    mime_type: mime.to_owned(),
                    filename: filename.to_owned(),
                    bytes,
                    width: w,
                    height: h,
                });
            } else if snap.kind == StreamKind::Attachment && !snap.extradata.is_empty() {
                let mime = snap
                    .metadata
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("mimetype"))
                    .map(|(_, v)| v.to_ascii_lowercase());
                let fname = snap
                    .metadata
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("filename"))
                    .map(|(_, v)| v.clone());
                let is_img = mime.as_deref().is_some_and(|m| m.starts_with("image/"))
                    || matches!(snap.codec_id, codec_ids::MJPEG | codec_ids::PNG)
                    || fname.as_deref().is_some_and(|f| {
                        let lower = f.to_ascii_lowercase();
                        lower.ends_with(".jpg")
                            || lower.ends_with(".jpeg")
                            || lower.ends_with(".png")
                    });
                if is_img {
                    let (default_mime, default_name, codec_id) =
                        cover_codec_meta(snap.codec_id, &snap.extradata);
                    let (w, h) = snap
                        .width
                        .zip(snap.height)
                        .or_else(|| parse_image_dimensions(&snap.extradata))
                        .map_or((None, None), |(w, h)| (Some(w), Some(h)));
                    covers.push(ExtractedCover {
                        stream_index: snap.index,
                        codec_id,
                        mime_type: mime.unwrap_or_else(|| default_mime.to_owned()),
                        filename: fname.unwrap_or_else(|| default_name.to_owned()),
                        bytes: snap.extradata,
                        width: w,
                        height: h,
                    });
                }
            }
        }
        covers
    }

    /// 读取下一个媒体包；到达 EOF 返回 `Ok(false)`。
    pub fn read_packet(&mut self, pkt: &mut Packet) -> Result<bool, ToolboxError> {
        if self.cancel.is_cancelled() {
            return Err(ToolboxError::Cancelled);
        }
        pkt.unref();
        // SAFETY: `self.ctx` 与 `pkt` 均有效。
        let rc = unsafe { av_read_frame(self.ctx.as_ptr(), pkt.as_mut_ptr()) };
        if rc == AVERROR_EOF {
            return Ok(false);
        }
        if rc < 0 {
            return Err(map_ff_err("读取媒体数据包", rc, &self.cancel));
        }
        Ok(true)
    }
}

impl Drop for InputContext {
    fn drop(&mut self) {
        let mut ptr = self.ctx.as_ptr();
        // SAFETY: 先关闭 FFmpeg 输入上下文，确保此后不再触发中断回调。
        unsafe { avformat_close_input(&mut ptr) };
        if !self.interrupt_state.is_null() {
            // SAFETY: FFmpeg 上下文已关闭，`interrupt_state` 仅在 `Drop` 中回收一次。
            let _ = unsafe { Box::from_raw(self.interrupt_state) };
            self.interrupt_state = ptr::null_mut();
        }
    }
}

fn cover_codec_meta(codec_id: u32, bytes: &[u8]) -> (&'static str, &'static str, u32) {
    if codec_id == codec_ids::PNG || bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        ("image/png", "cover.png", codec_ids::PNG)
    } else {
        ("image/jpeg", "cover.jpg", codec_ids::MJPEG)
    }
}

/// 从 PNG IHDR 或 JPEG SOF 段解析封面图片宽高，供 MP4/MOV `attached_pic` 流填写有效尺寸。
fn parse_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG: 8 字节签名 + 4 字节长度 + "IHDR" + 4 字节宽 + 4 字节高
    if bytes.len() >= 24 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // JPEG: SOI (FF D8) 后扫描 SOF0/SOF1/SOF2 (FF C0..C2)
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 4 <= bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = bytes[i + 1];
            i += 2;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
                continue;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            if (0xC0..=0xC2).contains(&marker) && seg_len >= 7 {
                let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
                let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            i += seg_len;
        }
    }
    None
}

/// 自定义新建流的配置参数。
pub struct CustomStreamSpec<'a> {
    pub codec_type: sys::AVMediaType,
    pub codec_id: u32,
    pub time_base: AVRational,
    pub extradata: &'a [u8],
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub disposition: c_int,
    pub metadata: &'a BTreeMap<String, String>,
}

/// 安全封装的 FFmpeg 输出上下文（`AVFormatContext`）。
pub struct OutputContext {
    ctx: NonNull<AVFormatContext>,
    interrupt_state: *mut InterruptState,
    cancel: CancelToken,
    header_written: bool,
    trailer_written: bool,
}

impl OutputContext {
    /// 按指定封装格式创建输出文件上下文并打开底层文件句柄。
    pub fn create(
        path: &Path,
        muxer_name: &str,
        cancel: CancelToken,
    ) -> Result<Self, ToolboxError> {
        init_quiet_logs();
        if cancel.is_cancelled() {
            return Err(ToolboxError::Cancelled);
        }
        let cpath = path_to_cstring(path)?;
        let cmux = CString::new(muxer_name)
            .map_err(|_| ToolboxError::InvalidInput(format!("无效封装格式名：{muxer_name}")))?;

        let mut raw_ctx: *mut AVFormatContext = ptr::null_mut();
        // SAFETY: `cmux` 与 `cpath` 为有效 C 字符串，输出上下文指针由 FFmpeg 写入 `raw_ctx`。
        let rc = unsafe {
            avformat_alloc_output_context2(&mut raw_ctx, ptr::null(), cmux.as_ptr(), cpath.as_ptr())
        };
        if rc < 0 || raw_ctx.is_null() {
            return Err(map_ff_err("创建输出封装上下文", rc, &cancel));
        }
        let interrupt_state = Box::into_raw(Box::new(InterruptState {
            cancel: cancel.clone(),
        }));
        // SAFETY: `raw_ctx` 刚分配，绑定中断回调生命周期早于后续 I/O 打开。
        unsafe {
            (*raw_ctx).interrupt_callback = AVIOInterruptCB {
                callback: Some(interrupt_callback),
                opaque: interrupt_state as *mut c_void,
            };
        }
        let Some(ctx) = NonNull::new(raw_ctx) else {
            // SAFETY: 异常空指针回收回调状态。
            let _ = unsafe { Box::from_raw(interrupt_state) };
            return Err(ToolboxError::Ffmpeg {
                action: "创建输出封装上下文",
                code: -1,
                message: "FFmpeg 返回空输出上下文".to_owned(),
            });
        };
        let this = Self {
            ctx,
            interrupt_state,
            cancel: cancel.clone(),
            header_written: false,
            trailer_written: false,
        };

        let ofmt_flags = {
            // SAFETY: `ctx` 有效且刚完成分配。
            let ofmt = unsafe { (*this.ctx.as_ptr()).oformat };
            if ofmt.is_null() {
                0
            } else {
                // SAFETY: `ofmt` 指向静态只读 `AVOutputFormat`。
                unsafe { (*ofmt).flags }
            }
        };

        if (ofmt_flags & AVFMT_NOFILE) == 0 {
            let icb = AVIOInterruptCB {
                callback: Some(interrupt_callback),
                opaque: this.interrupt_state as *mut c_void,
            };
            // SAFETY: `this.ctx` 有效，`pb` 字段可写，`icb` 生命周期绑定在 `this` 上。
            let pb_ptr = unsafe { ptr::addr_of_mut!((*this.ctx.as_ptr()).pb) };
            // SAFETY: `pb_ptr`、`cpath`、`icb` 均有效，`avio_open2` 打开本地输出文件。
            let open_rc = unsafe {
                avio_open2(
                    pb_ptr,
                    cpath.as_ptr(),
                    AVIO_FLAG_WRITE,
                    &icb,
                    ptr::null_mut(),
                )
            };
            if open_rc < 0 {
                return Err(map_ff_err("打开输出文件", open_rc, &cancel));
            }
        }
        Ok(this)
    }

    /// 写入全局元数据。
    pub fn set_metadata(
        &mut self,
        metadata: &BTreeMap<String, String>,
    ) -> Result<(), ToolboxError> {
        // SAFETY: `self.ctx` 有效，获取其 `metadata` 成员地址。
        let meta_ptr = unsafe { ptr::addr_of_mut!((*self.ctx.as_ptr()).metadata) };
        for (k, v) in metadata {
            // 跳过 FFmpeg 自动维护的封装器内部键避免干扰目标容器
            if k.eq_ignore_ascii_case("major_brand")
                || k.eq_ignore_ascii_case("minor_version")
                || k.eq_ignore_ascii_case("compatible_brands")
                || k.eq_ignore_ascii_case("encoder")
            {
                continue;
            }
            dict_set(meta_ptr, k, v)?;
        }
        Ok(())
    }

    /// 写入章节列表到输出上下文（需在 `write_header` 之前调用；重复调用会先释放旧章节防止泄漏/越界）。
    pub fn set_chapters(&mut self, chapters: &[ChapterInfo]) -> Result<(), ToolboxError> {
        let count_u32 = u32::try_from(chapters.len())
            .map_err(|_| ToolboxError::InvalidInput("章节数量超出 u32 上限".to_owned()))?;
        {
            // SAFETY: `self.ctx` 有效，读取旧章节计数。
            let old_count = unsafe { (*self.ctx.as_ptr()).nb_chapters } as usize;
            // SAFETY: `self.ctx` 有效，读取旧章节指针数组。
            let old_arr = unsafe { (*self.ctx.as_ptr()).chapters };
            if !old_arr.is_null() {
                for i in 0..old_count {
                    // SAFETY: `i < old_count`。
                    let slot = unsafe { old_arr.add(i) };
                    // SAFETY: 读取旧章节节点指针。
                    let ch = unsafe { *slot };
                    if !ch.is_null() {
                        // SAFETY: 取得章节元数据字典地址。
                        let meta_ptr = unsafe { ptr::addr_of_mut!((*ch).metadata) };
                        // SAFETY: 释放章节元数据字典。
                        unsafe { av_dict_free(meta_ptr) };
                        // SAFETY: 释放单个 `AVChapter` 节点。
                        unsafe { av_free(ch as *mut c_void) };
                    }
                }
                // SAFETY: 释放旧章节指针数组。
                unsafe { av_free(old_arr as *mut c_void) };
                // SAFETY: 清空上下文上的旧指针与计数。
                let ctx_ref = unsafe { &mut *self.ctx.as_ptr() };
                ctx_ref.chapters = ptr::null_mut();
                ctx_ref.nb_chapters = 0;
            }
        }
        if count_u32 == 0 {
            return Ok(());
        }
        let ptr_size = std::mem::size_of::<*mut AVChapter>();
        let arr_bytes = chapters
            .len()
            .checked_mul(ptr_size)
            .ok_or_else(|| ToolboxError::InvalidInput("章节数量溢出".to_owned()))?;
        // SAFETY: 使用 FFmpeg 的 `av_mallocz` 分配章节指针数组，以便 `avformat_free_context` 经 `av_freep` 正确释放。
        let arr_raw = unsafe { av_mallocz(arr_bytes) } as *mut *mut AVChapter;
        if arr_raw.is_null() {
            return Err(ToolboxError::Ffmpeg {
                action: "分配章节表",
                code: -12,
                message: "无法分配章节数组".to_owned(),
            });
        }
        // 立即挂入上下文，这样中途出错时 `avformat_free_context` 会按 `nb_chapters` 自动回收全部已分配节点
        // SAFETY: `self.ctx` 有效且尚未写头，此前 `chapters` 为空。
        unsafe { (*self.ctx.as_ptr()).chapters = arr_raw };

        for (idx, ch) in chapters.iter().enumerate() {
            // SAFETY: 使用 `av_mallocz` 分配单个 `AVChapter`，所有字段初始为 0。
            let node = unsafe { av_mallocz(std::mem::size_of::<AVChapter>()) } as *mut AVChapter;
            if node.is_null() {
                return Err(ToolboxError::Ffmpeg {
                    action: "分配章节节点",
                    code: -12,
                    message: "无法分配 AVChapter".to_owned(),
                });
            }
            // SAFETY: `node` 非空且由当前函数独占初始化。
            let node_ref = unsafe { &mut *node };
            node_ref.id = if ch.id != 0 { ch.id } else { (idx + 1) as i64 };
            node_ref.time_base = MICROS_TB;
            node_ref.start = ch.start_us.max(0);
            node_ref.end = ch.end_us.max(node_ref.start);
            // 先挂进数组并递增 `nb_chapters`，确保即使下面 `dict_set` 失败也会由 FFmpeg 自动释放
            // SAFETY: `idx < chapters.len()`，计算 `arr_raw` 合法槽位指针。
            let slot = unsafe { arr_raw.add(idx) };
            // SAFETY: `slot` 指向 `arr_raw` 内部可写槽位。
            unsafe { *slot = node };
            // SAFETY: 更新已挂入的有效章节数。
            unsafe { (*self.ctx.as_ptr()).nb_chapters = (idx + 1) as u32 };
            if let Some(title) = &ch.title {
                // SAFETY: `node` 有效，获取其 `metadata` 字典地址。
                let ch_meta = unsafe { ptr::addr_of_mut!((*node).metadata) };
                dict_set(ch_meta, "title", title)?;
            }
        }
        Ok(())
    }

    /// 按源输入上下文的指定流参数新增一条音视频流，返回新流下标。
    pub fn add_copied_stream_from(
        &mut self,
        src: &InputContext,
        src_stream_index: usize,
        time_base: AVRational,
        override_extradata: Option<&[u8]>,
        disposition: c_int,
        metadata: &BTreeMap<String, String>,
    ) -> Result<usize, ToolboxError> {
        let src_par = src.raw_codecpar(src_stream_index).ok_or_else(|| {
            ToolboxError::InvalidInput(format!("流 #{src_stream_index} 缺少编码参数"))
        })?;
        let out_idx = self.stream_count();
        // SAFETY: `self.ctx` 有效，`avformat_new_stream` 在其内部追加并拥有一条 `AVStream`。
        let st = unsafe { avformat_new_stream(self.ctx.as_ptr(), ptr::null()) };
        if st.is_null() {
            return Err(ToolboxError::Ffmpeg {
                action: "创建输出流",
                code: -12,
                message: "avformat_new_stream 失败".to_owned(),
            });
        }
        // SAFETY: `st` 刚创建，获取其 `codecpar` 指针。
        let dst_par = unsafe { (*st).codecpar };
        // SAFETY: `dst_par` 与 `src_par` 均有效，`avcodec_parameters_copy` 深拷贝全部编码参数与 extradata。
        let rc = unsafe { avcodec_parameters_copy(dst_par, src_par) };
        if rc < 0 {
            return Err(map_ff_err("复制流编码参数", rc, &self.cancel));
        }
        // 清除容器专有 codec_tag 让目标封装器自行选择规范 tag（例如 MKV→MP4 时避免冲突）
        // SAFETY: `dst_par` 有效，修改 `codec_tag`。
        unsafe { (*dst_par).codec_tag = 0 };
        if let Some(extra) = override_extradata {
            set_codecpar_extradata(dst_par, extra)?;
        }
        // SAFETY: `st` 有效，设置时间基。
        unsafe { (*st).time_base = time_base };
        // SAFETY: `st` 有效，设置 disposition。
        unsafe { (*st).disposition = disposition };
        // SAFETY: `st` 有效，获取流元数据字典地址。
        let st_meta = unsafe { ptr::addr_of_mut!((*st).metadata) };
        for (k, v) in metadata {
            dict_set(st_meta, k, v)?;
        }
        Ok(out_idx)
    }

    /// 直接按参数构建新流（用于 FLV 解复用流、外挂软字幕流或封面流）。
    pub fn add_custom_stream(&mut self, spec: CustomStreamSpec<'_>) -> Result<usize, ToolboxError> {
        let out_idx = self.stream_count();
        // SAFETY: `self.ctx` 有效，创建新输出流。
        let st = unsafe { avformat_new_stream(self.ctx.as_ptr(), ptr::null()) };
        if st.is_null() {
            return Err(ToolboxError::Ffmpeg {
                action: "创建自定义输出流",
                code: -12,
                message: "avformat_new_stream 失败".to_owned(),
            });
        }
        // SAFETY: `st` 有效，读取其 `codecpar` 指针。
        let par = unsafe { (*st).codecpar };
        // SAFETY: `par` 非空且由当前输出流独占，写入编码参数字段。
        let par_ref = unsafe { &mut *par };
        par_ref.codec_type = spec.codec_type;
        par_ref.codec_id = spec.codec_id as sys::AVCodecID;
        par_ref.codec_tag = 0;
        if let Some(w) = spec.width {
            par_ref.width = w as c_int;
        }
        if let Some(h) = spec.height {
            par_ref.height = h as c_int;
        }
        if let Some(sr) = spec.sample_rate {
            par_ref.sample_rate = sr as c_int;
        }
        if let Some(ch) = spec.channels {
            par_ref.ch_layout.nb_channels = ch as c_int;
            match ch {
                1 => {
                    par_ref.ch_layout.order = 1 as sys::AVChannelOrder;
                    par_ref.ch_layout.u.mask = 0x4;
                }
                2 => {
                    par_ref.ch_layout.order = 1 as sys::AVChannelOrder;
                    par_ref.ch_layout.u.mask = 0x3;
                }
                6 => {
                    par_ref.ch_layout.order = 1 as sys::AVChannelOrder;
                    par_ref.ch_layout.u.mask = 0x3F;
                }
                8 => {
                    par_ref.ch_layout.order = 1 as sys::AVChannelOrder;
                    par_ref.ch_layout.u.mask = 0x63F;
                }
                _ => {
                    // 非常见声道数用 AV_CHANNEL_ORDER_UNSPEC (0)，避免 NATIVE+mask=0 违反 av_channel_layout_check
                    par_ref.ch_layout.order = 0 as sys::AVChannelOrder;
                    par_ref.ch_layout.u.mask = 0;
                }
            }
        }
        if !spec.extradata.is_empty() {
            set_codecpar_extradata(par, spec.extradata)?;
        }
        // SAFETY: `st` 有效，设置时间基。
        unsafe { (*st).time_base = spec.time_base };
        // SAFETY: `st` 有效，设置 disposition。
        unsafe { (*st).disposition = spec.disposition };
        // SAFETY: `st` 有效，获取流元数据地址。
        let st_meta = unsafe { ptr::addr_of_mut!((*st).metadata) };
        for (k, v) in spec.metadata {
            dict_set(st_meta, k, v)?;
        }
        Ok(out_idx)
    }

    /// 添加封面流：MP4/MOV 走 `AV_DISPOSITION_ATTACHED_PIC` 视频流（需在 `write_header` 后写单帧包），
    /// MKV 走 `AVMEDIA_TYPE_ATTACHMENT` 附件流（在写头时自动写入）。返回 `Some(stream_idx)` 表示需要在写头后写出封面包。
    pub fn add_cover_stream(
        &mut self,
        cover: &ExtractedCover,
        container: TargetContainer,
    ) -> Result<Option<usize>, ToolboxError> {
        if container == TargetContainer::Mkv {
            let mut meta = BTreeMap::new();
            meta.insert("filename".to_owned(), cover.filename.clone());
            meta.insert("mimetype".to_owned(), cover.mime_type.clone());
            self.add_custom_stream(CustomStreamSpec {
                codec_type: AVMEDIA_TYPE_ATTACHMENT,
                codec_id: cover.codec_id,
                time_base: MILLIS_TB,
                extradata: &cover.bytes,
                width: cover.width,
                height: cover.height,
                sample_rate: None,
                channels: None,
                disposition: 0,
                metadata: &meta,
            })?;
            Ok(None)
        } else {
            let empty_meta = BTreeMap::new();
            let (w, h) = cover
                .width
                .zip(cover.height)
                .or_else(|| parse_image_dimensions(&cover.bytes))
                .unwrap_or((1, 1));
            let idx = self.add_custom_stream(CustomStreamSpec {
                codec_type: AVMEDIA_TYPE_VIDEO,
                codec_id: cover.codec_id,
                time_base: AVRational { num: 1, den: 90000 },
                extradata: &[],
                width: Some(w),
                height: Some(h),
                sample_rate: None,
                channels: None,
                disposition: AV_DISPOSITION_ATTACHED_PIC,
                metadata: &empty_meta,
            })?;
            Ok(Some(idx))
        }
    }

    /// 写出容器文件头（MP4/MOV 自动开启 `+faststart` 使 `moov` 前置）。
    pub fn write_header(&mut self, container: TargetContainer) -> Result<(), ToolboxError> {
        let mut opts: *mut AVDictionary = ptr::null_mut();
        if container.is_isobmff() {
            dict_set(&mut opts, "movflags", "+faststart")?;
        }
        // SAFETY: `self.ctx` 已完成流与元数据配置，`opts` 为有效选项字典。
        let rc = unsafe { avformat_write_header(self.ctx.as_ptr(), &mut opts) };
        if !opts.is_null() {
            // SAFETY: 释放未被封装器消费的残留选项字典。
            unsafe { av_dict_free(&mut opts) };
        }
        if rc < 0 {
            return Err(map_ff_err("写入容器头", rc, &self.cancel));
        }
        self.header_written = true;
        Ok(())
    }

    pub fn stream_count(&self) -> usize {
        // SAFETY: `self.ctx` 有效。
        unsafe { (*self.ctx.as_ptr()).nb_streams as usize }
    }

    pub fn stream_time_base(&self, index: usize) -> Option<AVRational> {
        if index >= self.stream_count() {
            return None;
        }
        // SAFETY: `self.ctx` 有效，读取 `streams` 数组基址。
        let streams = unsafe { (*self.ctx.as_ptr()).streams };
        if streams.is_null() {
            return None;
        }
        // SAFETY: `index < nb_streams`。
        let slot = unsafe { streams.add(index) };
        // SAFETY: `slot` 指向 `streams` 数组合法槽位。
        let st = unsafe { *slot };
        if st.is_null() {
            return None;
        }
        // SAFETY: `st` 指向有效 `AVStream`。
        Some(unsafe { (*st).time_base })
    }

    /// 写入交错数据包。
    pub fn write_packet(&mut self, pkt: &mut Packet) -> Result<(), ToolboxError> {
        if self.cancel.is_cancelled() {
            return Err(ToolboxError::Cancelled);
        }
        // SAFETY: `self.ctx` 已写头且 `pkt` 有效，`av_interleaved_write_frame` 消费并重置 `pkt`。
        let rc = unsafe { av_interleaved_write_frame(self.ctx.as_ptr(), pkt.as_mut_ptr()) };
        if rc < 0 {
            return Err(map_ff_err("写入媒体数据包", rc, &self.cancel));
        }
        Ok(())
    }

    /// 写出 MP4/MOV 的单帧封面数据包（需在 `write_header` 之后立即调用）。
    pub fn write_cover_packet(
        &mut self,
        stream_index: usize,
        bytes: &[u8],
    ) -> Result<(), ToolboxError> {
        let mut pkt = Packet::from_bytes(bytes)?;
        let p = pkt.raw_mut();
        p.stream_index = stream_index as c_int;
        p.pts = 0;
        p.dts = 0;
        p.duration = 0;
        p.flags = AV_PKT_FLAG_KEY;
        p.pos = -1;
        self.write_packet(&mut pkt)
    }

    /// 写出容器尾并关闭底层文件。
    pub fn finish(mut self) -> Result<(), ToolboxError> {
        if self.header_written && !self.trailer_written {
            // SAFETY: `self.ctx` 已写头且未写尾，此处写尾并刷新交错缓冲。
            let rc = unsafe { av_write_trailer(self.ctx.as_ptr()) };
            self.trailer_written = true;
            if rc < 0 {
                return Err(map_ff_err("写入容器尾", rc, &self.cancel));
            }
        }
        self.close_io()?;
        Ok(())
    }

    fn close_io(&mut self) -> Result<(), ToolboxError> {
        // SAFETY: `self.ctx` 有效，读取 `pb` 地址。
        let pb_ptr = unsafe { ptr::addr_of_mut!((*self.ctx.as_ptr()).pb) };
        // SAFETY: 检查 `pb` 是否已打开。
        let is_open = unsafe { !(*pb_ptr).is_null() };
        if is_open {
            // SAFETY: `avio_closep` 关闭输出文件句柄并将 `pb` 置空。
            let rc = unsafe { avio_closep(pb_ptr) };
            if rc < 0 {
                return Err(map_ff_err("关闭输出文件", rc, &self.cancel));
            }
        }
        Ok(())
    }
}

impl Drop for OutputContext {
    fn drop(&mut self) {
        let _ = self.close_io();
        // SAFETY: 关闭底层 `pb` 之后再释放 `AVFormatContext`，避免释放顺序问题。
        unsafe { avformat_free_context(self.ctx.as_ptr()) };
        if !self.interrupt_state.is_null() {
            // SAFETY: `AVFormatContext` 与 `AVIOContext` 均已释放，安全回收中断状态。
            let _ = unsafe { Box::from_raw(self.interrupt_state) };
            self.interrupt_state = ptr::null_mut();
        }
    }
}

/// 为 `AVCodecParameters` 安全设置 `extradata`（含 `AV_INPUT_BUFFER_PADDING_SIZE` 零填充）。
fn set_codecpar_extradata(par: *mut AVCodecParameters, data: &[u8]) -> Result<(), ToolboxError> {
    let old_ptr = {
        // SAFETY: `par` 非空且由调用方独占修改。
        let r = unsafe { &mut *par };
        let prev = r.extradata;
        r.extradata = ptr::null_mut();
        r.extradata_size = 0;
        prev
    };
    if !old_ptr.is_null() {
        // SAFETY: 旧 `extradata` 由 FFmpeg 分配，使用 `av_free` 释放。
        unsafe { av_free(old_ptr as *mut c_void) };
    }
    if data.is_empty() {
        return Ok(());
    }
    let data_len_i32 = c_int::try_from(data.len())
        .map_err(|_| ToolboxError::InvalidInput("extradata 长度超出 c_int 上限".to_owned()))?;
    let alloc_len = data
        .len()
        .checked_add(AV_INPUT_BUFFER_PADDING_SIZE as usize)
        .ok_or_else(|| ToolboxError::InvalidInput("extradata 长度溢出".to_owned()))?;
    // SAFETY: 使用 `av_mallocz` 分配含尾部零填充的 `extradata` 缓冲区。
    let buf = unsafe { av_mallocz(alloc_len) } as *mut u8;
    if buf.is_null() {
        return Err(ToolboxError::Ffmpeg {
            action: "分配 extradata",
            code: -12,
            message: "无法分配 extradata".to_owned(),
        });
    }
    // SAFETY: `buf` 有效可写 `data.len()` 字节且与 `data` 不重叠。
    unsafe { ptr::copy_nonoverlapping(data.as_ptr(), buf, data.len()) };
    // SAFETY: 将所有权挂回 `par`，后续由 `avformat_free_context` 经 `av_freep` 自动释放。
    let r = unsafe { &mut *par };
    r.extradata = buf;
    r.extradata_size = data_len_i32;
    Ok(())
}

/// 构建规范流 disposition 位掩码。
pub fn build_disposition(default: bool, forced: bool) -> c_int {
    let mut disp = 0;
    if default {
        disp |= AV_DISPOSITION_DEFAULT;
    }
    if forced {
        disp |= AV_DISPOSITION_FORCED;
    }
    disp
}

/// 字幕流的 FFmpeg `AVCodecID`（供外挂/内封软字幕创建流）。
pub fn subtitle_codec_id(kind: SubtitleCodecKind) -> u32 {
    match kind {
        SubtitleCodecKind::SubRip => codec_ids::SUBRIP,
        SubtitleCodecKind::Ass => codec_ids::ASS,
        SubtitleCodecKind::MovText => codec_ids::MOV_TEXT,
    }
}

/// 内部支持的软字幕目标编码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleCodecKind {
    SubRip,
    Ass,
    MovText,
}

/// 单条流的逐包与解码摘要（用于无损往返验收测试核对每一帧/每一包 100% 一致）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamVerificationDigest {
    pub stream_index: usize,
    pub kind: StreamKind,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub is_default: bool,
    pub packet_count: u64,
    /// 所有数据包原始字节按顺序拼接的 SHA-256 摘要
    pub packet_sha256: String,
    /// 使用内置解码器解码出的帧数（有解码器时 > 0，验证压缩包可完整无损解码）
    pub decoded_frames: u64,
    /// 第一个与最后一个有效 PTS（微秒）
    pub first_pts_us: Option<i64>,
    pub last_pts_us: Option<i64>,
}

/// 完整媒体文件逐包与解码摘要报告（验收测试核心核对工具）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaVerificationDigest {
    pub streams: Vec<StreamVerificationDigest>,
    pub chapters: Vec<ChapterInfo>,
    pub cover_sha256s: Vec<String>,
}

/// 内部安全 RAII 包装的 `AVCodecContext` + `AVFrame`（用于解码验收）。
struct DecoderHandle {
    ctx: NonNull<AVCodecContext>,
    frame: NonNull<AVFrame>,
}

impl DecoderHandle {
    fn open(par: *const AVCodecParameters) -> Option<Self> {
        // SAFETY: `par` 非空有效，读取 `codec_id`。
        let codec_id = unsafe { (*par).codec_id };
        // SAFETY: 查找内置解码器（精简静态 FFmpeg 支持 h264/hevc/vp9/aac）。
        let codec = unsafe { avcodec_find_decoder(codec_id) };
        if codec.is_null() {
            return None;
        }
        // SAFETY: 分配解码器上下文。
        let ctx_ptr = unsafe { avcodec_alloc_context3(codec) };
        let ctx = NonNull::new(ctx_ptr)?;
        // SAFETY: 复制编码参数到解码器上下文。
        let copy_rc = unsafe { avcodec_parameters_to_context(ctx.as_ptr(), par) };
        if copy_rc < 0 {
            let mut p = ctx.as_ptr();
            // SAFETY: 拷贝失败立即释放已分配上下文。
            unsafe { avcodec_free_context(&mut p) };
            return None;
        }
        // SAFETY: 打开解码器。
        let open_rc = unsafe { avcodec_open2(ctx.as_ptr(), codec, ptr::null_mut()) };
        if open_rc < 0 {
            let mut p = ctx.as_ptr();
            // SAFETY: 打开失败立即释放上下文。
            unsafe { avcodec_free_context(&mut p) };
            return None;
        }
        // SAFETY: 分配解码帧缓冲。
        let frame_ptr = unsafe { av_frame_alloc() };
        let Some(frame) = NonNull::new(frame_ptr) else {
            let mut p = ctx.as_ptr();
            // SAFETY: 帧分配失败释放解码器上下文。
            unsafe { avcodec_free_context(&mut p) };
            return None;
        };
        Some(Self { ctx, frame })
    }

    fn decode_packet(&mut self, pkt: Option<&Packet>) -> u64 {
        let pkt_ptr = pkt.map_or(ptr::null(), Packet::as_ptr);
        // SAFETY: 发送数据包（或空指针刷出尾帧）给已打开的解码器。
        let send_rc = unsafe { avcodec_send_packet(self.ctx.as_ptr(), pkt_ptr) };
        if send_rc < 0 {
            return 0;
        }
        let mut count = 0u64;
        loop {
            // SAFETY: 接收解码后的帧写入 `self.frame`。
            let rc = unsafe { avcodec_receive_frame(self.ctx.as_ptr(), self.frame.as_ptr()) };
            if rc == 0 {
                count += 1;
            } else {
                break;
            }
        }
        count
    }
}

impl Drop for DecoderHandle {
    fn drop(&mut self) {
        let mut frame = self.frame.as_ptr();
        // SAFETY: 释放由 `av_frame_alloc` 分配的 `AVFrame`。
        unsafe { av_frame_free(&mut frame) };
        let mut ctx = self.ctx.as_ptr();
        // SAFETY: 释放由 `avcodec_alloc_context3` 分配的 `AVCodecContext`。
        unsafe { avcodec_free_context(&mut ctx) };
    }
}

/// 对本地媒体文件执行逐包 SHA-256 与真实解码帧计数核验（供集成验收测试使用）。
pub fn verify_media_digest(path: &Path) -> Result<MediaVerificationDigest, ToolboxError> {
    use sha2::{Digest, Sha256};

    let cancel = CancelToken::new();
    let mut input = InputContext::open(path, cancel)?;
    let snaps = input.streams();
    let chapters = input.chapters();
    let covers = input.extract_covers();
    let cover_sha256s = covers
        .iter()
        .map(|c| {
            let mut h = Sha256::new();
            h.update(&c.bytes);
            h.finalize().iter().map(|b| format!("{b:02x}")).collect()
        })
        .collect();

    struct Acc {
        snap: StreamSnapshot,
        hasher: Sha256,
        packets: u64,
        decoded_frames: u64,
        decoder: Option<DecoderHandle>,
        first_pts_us: Option<i64>,
        last_pts_us: Option<i64>,
    }

    let mut accs: Vec<Option<Acc>> = vec![];
    accs.resize_with(input.stream_count(), || None);
    for snap in snaps {
        if snap.is_attached_pic || snap.kind == StreamKind::Attachment {
            continue;
        }
        let decoder = if matches!(snap.kind, StreamKind::Video | StreamKind::Audio) {
            input.raw_codecpar(snap.index).and_then(DecoderHandle::open)
        } else {
            None
        };
        let idx = snap.index;
        accs[idx] = Some(Acc {
            snap,
            hasher: Sha256::new(),
            packets: 0,
            decoded_frames: 0,
            decoder,
            first_pts_us: None,
            last_pts_us: None,
        });
    }

    let mut pkt = Packet::new()?;
    while input.read_packet(&mut pkt)? {
        let Some(idx) = pkt.stream_index() else {
            continue;
        };
        let Some(Some(acc)) = accs.get_mut(idx) else {
            continue;
        };
        let data = pkt.data();
        // 对 mov_text 空清屏包（2 字节长度=0）跳过不计入有效字幕包，便于 MKV ↔ MP4 对比
        if acc.snap.kind == StreamKind::Subtitle
            && acc.snap.codec_id == codec_ids::MOV_TEXT
            && data.len() == 2
            && data == [0, 0]
        {
            continue;
        }
        // AAC 如带 ADTS 头则先剥离再算摘要，确保 TS/MP4/MKV 间纯载荷可比
        let payload = if acc.snap.codec_id == codec_ids::AAC {
            crate::audio_writer::strip_adts_header(data).map_or(data, |(raw, _)| raw)
        } else {
            data
        };
        acc.hasher.update(payload);
        acc.packets += 1;
        let pts = pkt.raw_ref().pts;
        if pts != AV_NOPTS_VALUE {
            let pts_us = rescale_ts(pts, acc.snap.time_base, MICROS_TB);
            if acc.first_pts_us.is_none() {
                acc.first_pts_us = Some(pts_us);
            }
            acc.last_pts_us = Some(acc.last_pts_us.map_or(pts_us, |prev| prev.max(pts_us)));
        }
        if let Some(dec) = acc.decoder.as_mut() {
            acc.decoded_frames += dec.decode_packet(Some(&pkt));
        }
    }

    let mut streams = Vec::new();
    for mut acc in accs.into_iter().flatten() {
        if let Some(dec) = acc.decoder.as_mut() {
            acc.decoded_frames += dec.decode_packet(None);
        }
        let digest = acc.hasher.finalize();
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let lang = acc
            .snap
            .metadata
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("language"))
            .and_then(|(_, v)| crate::lang::normalize_language(v));
        let title = acc
            .snap
            .metadata
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("title"))
            .map(|(_, v)| v.clone());
        streams.push(StreamVerificationDigest {
            stream_index: acc.snap.index,
            kind: acc.snap.kind,
            codec: acc.snap.codec_name,
            language: lang,
            title,
            is_default: (acc.snap.disposition & AV_DISPOSITION_DEFAULT) != 0,
            packet_count: acc.packets,
            packet_sha256: hex,
            decoded_frames: acc.decoded_frames,
            first_pts_us: acc.first_pts_us,
            last_pts_us: acc.last_pts_us,
        });
    }

    Ok(MediaVerificationDigest {
        streams,
        chapters,
        cover_sha256s,
    })
}
