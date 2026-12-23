//! HLS（m3u8 / DASH）本地动态与静态播放列表及分片只读服务。
//!
//! 直接复用 `hs-m3u8` 写入 `work_dir/tracks/<轨道>/` 的已解密、已校验、原子落盘分片（`.seg` 与 `init-<指纹>.mp4`），
//! 零重复网络请求、零原站风控风险，天然兼容 AES-128 加密、伪装头去壳、多音轨、WebVTT 字幕与直播录制；
//! 下载完成且输出为本地 HLS 目录时则直接只读服务成品目录。

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hs_m3u8_core::{JobControl, TrackKind, VodManifest, VodTrackManifest};
use serde::Deserialize;
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use crate::file::open_no_follow;
use crate::stream::{
    ParsedRange, parse_range_header, read_file_slice, wait_poll_or_disconnect,
    write_simple_response,
};

/// 首次请求动态播放列表但尚无清单/分片落盘时最多等待时长。
const INITIAL_SEGMENT_WAIT_TIMEOUT: Duration = Duration::from_secs(12);
/// 点播快进请求尚未落盘分片时按需提权等待上限。
const WAIT_SEGMENT_TIMEOUT: Duration = Duration::from_secs(60);
/// 等待未落盘分片期间重新确认提权的周期，防止并发探针覆盖提权槽位。
const REASSERT_PRIORITY_INTERVAL: Duration = Duration::from_secs(1);
/// 点播首片并发乱序（如第 1 片比第 0 片早几毫秒落盘）时短暂等待前序片的窗口。
const HEAD_ORDER_GRACE: Duration = Duration::from_millis(250);
/// 静态/动态分片写出单块大小（64 KiB）。
const HLS_CHUNK_BYTES: usize = 64 * 1024;

/// 单个 HLS 流令牌在会话期内的单调状态（确保 `EXT-X-MEDIA-SEQUENCE` 绝不回退）。
#[derive(Default)]
pub(crate) struct HlsStreamState {
    /// 各轨首次对外发布时锁定的起始 `(session, sequence)`；此后刷新绝不把更早序号插到前面。
    locked_start: HashMap<usize, (u32, u64)>,
    /// 各轨已嗅探的独立分片扩展名缓存（无 init 段的 TS / AAC / MP3 / AC-3）。
    ext_cache: HashMap<usize, &'static str>,
}

/// HLS 本地流数据源描述。
#[derive(Clone)]
pub(crate) struct HlsStreamSource {
    pub work_dir: PathBuf,
    /// 成品本地 HLS 目录（`OutputSpec::Hls` 或 `OutputSpec::Both.hls`）；存在且任务完成时优先直接服务。
    pub final_hls_dir: Option<PathBuf>,
    /// 查询任务是否已确认完成（`Status::Done`）。
    pub is_task_done: Arc<dyn Fn() -> bool + Send + Sync>,
    /// 查询运行中 HLS 任务的 [`JobControl`]，用于读取完整点播清单与快进按需提权。
    pub vod_control: Arc<dyn Fn() -> Option<JobControl> + Send + Sync>,
    pub live: bool,
    pub state: Arc<Mutex<HlsStreamState>>,
}

/// 分片文件名解析结果（对应 `hs-m3u8` `workdir/names.rs` 规范）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSegment {
    session: u32,
    sequence: u64,
    discontinuity: u64,
    /// init 段文件名（如 `init-0123456789abcdef.mp4`），无 init 段为 `None`
    init_file: Option<String>,
    duration_us: u64,
    /// 去掉 `.seg` 后的文件主干（用于构造带真实媒体后缀的只读 URI）
    stem: String,
    path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaylistMode {
    Vod,
    Event { ended: bool },
}

struct SegmentRequest<'a> {
    track_idx: usize,
    sequence: u64,
    actual_name: &'a str,
    path: &'a Path,
    mime: &'a str,
    range_header: Option<&'a str>,
    head_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackRole {
    Variant,
    Audio,
    Subtitles,
}

#[derive(Debug, Clone)]
struct TrackMeta {
    index: usize,
    role: TrackRole,
    name: String,
    language: Option<String>,
    default: bool,
    forced: bool,
}

#[derive(Debug, Clone, Default)]
struct JobLayout {
    bandwidth: Option<u64>,
    resolution: Option<(u32, u32)>,
    codecs: Option<String>,
    tracks: Vec<TrackMeta>,
}

#[derive(Deserialize)]
struct RawJobFile {
    #[serde(default)]
    audio_only: bool,
    #[serde(default)]
    selection: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct RawVariant {
    #[serde(default)]
    bandwidth: Option<u64>,
    #[serde(default)]
    resolution: Option<RawResolution>,
    #[serde(default)]
    codecs: Option<String>,
}

#[derive(Deserialize)]
struct RawResolution {
    width: u32,
    height: u32,
}

#[derive(Deserialize)]
struct RawRendition {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    default: bool,
    #[serde(default)]
    forced: bool,
}

struct DiskFileServe<'a> {
    path: &'a Path,
    mime: &'a str,
    range_header: Option<&'a str>,
    head_only: bool,
}

async fn is_task_done_async(is_task_done: &Arc<dyn Fn() -> bool + Send + Sync>) -> bool {
    let f = Arc::clone(is_task_done);
    tokio::task::spawn_blocking(move || f())
        .await
        .unwrap_or(false)
}

/// 处理 `/stream/<token>/<rel_path>` 下的全部 HLS 路由（主/媒体 m3u8、分片与 init 段）。
pub(crate) async fn handle_hls_request(
    socket: &mut TcpStream,
    source: &HlsStreamSource,
    rel_path: &str,
    range_header: Option<&str>,
    head_only: bool,
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> std::io::Result<()> {
    let rel = rel_path.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.m3u8" } else { rel };

    // 1. 若任务已完成且成品本地 HLS 目录存在，直接只读托管成品目录
    if let Some(dir) = &source.final_hls_dir
        && is_task_done_async(&source.is_task_done).await
        && dir.join("index.m3u8").is_file()
    {
        return serve_static_hls_file(
            socket,
            dir,
            rel,
            range_header,
            head_only,
            shutdown,
            token_cancel,
        )
        .await;
    }

    // 2. 动态 work_dir 路由：
    //    - index.m3u8（或任意 *.m3u8 入口名） -> 单轨媒体列表或多轨主列表
    //    - track/<t>/index.m3u8             -> 第 t 轨媒体列表
    //    - track/<t>/init-<16hex>.mp4       -> init 段
    //    - track/<t>/seg/<stem>.<ext>       -> 已解密原子分片
    if rel == "index.m3u8" || (!rel.contains('/') && rel.ends_with(".m3u8")) {
        return serve_root_playlist(socket, source, head_only, shutdown, token_cancel).await;
    }

    if let Some(rest) = rel.strip_prefix("track/") {
        let Some((track_str, tail)) = rest.split_once('/') else {
            return write_404(socket).await;
        };
        let Ok(track_idx) = track_str.parse::<usize>() else {
            return write_404(socket).await;
        };
        if track_idx.to_string() != track_str {
            return write_404(socket).await;
        }
        if tail == "index.m3u8" {
            return serve_track_playlist(
                socket,
                source,
                track_idx,
                head_only,
                shutdown,
                token_cancel,
            )
            .await;
        }
        if is_valid_init_name(tail) {
            let path = source.work_dir.join("tracks").join(track_str).join(tail);
            return serve_disk_file(
                socket,
                DiskFileServe {
                    path: &path,
                    mime: "video/mp4",
                    range_header,
                    head_only,
                },
                shutdown,
                token_cancel,
            )
            .await;
        }
        if let Some(seg_req) = tail.strip_prefix("seg/") {
            let Some((stem, ext)) = seg_req.rsplit_once('.') else {
                return write_404(socket).await;
            };
            let actual_name = format!("{stem}.seg");
            let Some(parsed) = parse_segment_name(&actual_name, PathBuf::new()) else {
                return write_404(socket).await;
            };
            let path = source
                .work_dir
                .join("tracks")
                .join(track_str)
                .join(&actual_name);
            return serve_segment_on_demand(
                socket,
                source,
                SegmentRequest {
                    track_idx,
                    sequence: parsed.sequence,
                    actual_name: &actual_name,
                    path: &path,
                    mime: mime_for_hls_ext(ext),
                    range_header,
                    head_only,
                },
                shutdown,
                token_cancel,
            )
            .await;
        }
    }

    write_404(socket).await
}

/// 提供点播/直播分片：磁盘已落盘时 0ms 直读；点播运行中请求尚未落盘的计划内分片时，
/// 立即触发 `JobControl::prioritize_segment` 提权并等待原子落盘，客户端断开或任务暂停时立即退出。
async fn serve_segment_on_demand(
    socket: &mut TcpStream,
    source: &HlsStreamSource,
    req: SegmentRequest<'_>,
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> std::io::Result<()> {
    let file = DiskFileServe {
        path: req.path,
        mime: req.mime,
        range_header: req.range_header,
        head_only: req.head_only,
    };
    if is_regular_file(req.path).await {
        return serve_disk_file(socket, file, shutdown, token_cancel).await;
    }
    if source.live {
        return write_404(socket).await;
    }
    let Some(ctl) = (source.vod_control)() else {
        return write_404(socket).await;
    };
    // 未发布完整点播清单前不可能存在合法未落盘分片 URI，直接拒绝，防止未校验请求覆盖提权槽位或空等
    let Some(manifest) = ctl.vod_manifest() else {
        return write_404(socket).await;
    };
    let planned = manifest.tracks.get(req.track_idx).is_some_and(|t| {
        t.segments
            .iter()
            .any(|s| s.sequence == req.sequence && s.file_name == req.actual_name)
    });
    if !planned {
        return write_404(socket).await;
    }

    ctl.prioritize_segment(req.track_idx, req.sequence);
    let deadline = Instant::now() + WAIT_SEGMENT_TIMEOUT;
    let mut last_assert = Instant::now();
    loop {
        if is_regular_file(req.path).await {
            return serve_disk_file(socket, file, shutdown, token_cancel).await;
        }
        if Instant::now() >= deadline {
            break;
        }
        // 运行中任务若结束、暂停或失败，`vod_control()` 会立即返回 None，无需在热循环内同步锁库
        let Some(live_ctl) = (source.vod_control)() else {
            break;
        };
        if last_assert.elapsed() >= REASSERT_PRIORITY_INTERVAL {
            live_ctl.prioritize_segment(req.track_idx, req.sequence);
            last_assert = Instant::now();
        }
        if !wait_poll_or_disconnect(socket, shutdown, token_cancel).await {
            return Ok(());
        }
    }
    if is_regular_file(req.path).await {
        return serve_disk_file(socket, file, shutdown, token_cancel).await;
    }
    write_404(socket).await
}

async fn is_regular_file(path: &Path) -> bool {
    let check_path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        open_no_follow(&check_path)
            .and_then(|f| f.metadata())
            .is_ok_and(|m| m.file_type().is_file())
    })
    .await
    .unwrap_or(false)
}

async fn serve_root_playlist(
    socket: &mut TcpStream,
    source: &HlsStreamSource,
    head_only: bool,
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> std::io::Result<()> {
    let playlist = wait_and_build_playlist(socket, source, None, shutdown, token_cancel).await;
    let Some(body) = playlist else {
        return write_404(socket).await;
    };
    write_m3u8_response(socket, &body, head_only, shutdown, token_cancel).await
}

async fn serve_track_playlist(
    socket: &mut TcpStream,
    source: &HlsStreamSource,
    track_idx: usize,
    head_only: bool,
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> std::io::Result<()> {
    let playlist =
        wait_and_build_playlist(socket, source, Some(track_idx), shutdown, token_cancel).await;
    let Some(body) = playlist else {
        return write_404(socket).await;
    };
    write_m3u8_response(socket, &body, head_only, shutdown, token_cancel).await
}

async fn wait_and_build_playlist(
    socket: &TcpStream,
    source: &HlsStreamSource,
    track_idx: Option<usize>,
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> Option<String> {
    let deadline = Instant::now() + INITIAL_SEGMENT_WAIT_TIMEOUT;
    let mut grace_until: Option<Instant> = None;
    loop {
        if shutdown.is_cancelled() || token_cancel.is_cancelled() {
            return None;
        }
        // 点播运行中：优先等待并采用 VodManifest 输出完整片长 VOD 播放列表，支持任意时间点快进按需提权
        if !source.live
            && let Some(ctl) = (source.vod_control)()
        {
            if let Some(manifest) = ctl.vod_manifest() {
                let work_dir = source.work_dir.clone();
                let state = source.state.clone();
                return tokio::task::spawn_blocking(move || {
                    build_vod_manifest_playlist(&manifest, &work_dir, &state, track_idx)
                })
                .await
                .ok()
                .flatten();
            }
            if Instant::now() < deadline {
                if !wait_poll_or_disconnect(socket, shutdown, token_cancel).await {
                    return None;
                }
                continue;
            }
        }
        let work_dir = source.work_dir.clone();
        let done = is_task_done_async(&source.is_task_done).await;
        let live = source.live;
        let state = source.state.clone();
        let built = tokio::task::spawn_blocking(move || {
            build_playlist_snapshot(&work_dir, &state, track_idx, done, live)
        })
        .await
        .ok()?;
        match built {
            PlaylistOutcome::Ready(text) => return Some(text),
            PlaylistOutcome::WaitHeadOrder(fallback_text) => {
                let until = *grace_until.get_or_insert_with(|| Instant::now() + HEAD_ORDER_GRACE);
                if Instant::now() >= until || Instant::now() >= deadline {
                    // 短暂等待已过：锁定当前最早可用分片立即开播
                    let work_dir = source.work_dir.clone();
                    let done = is_task_done_async(&source.is_task_done).await;
                    let state = source.state.clone();
                    let committed = tokio::task::spawn_blocking(move || {
                        build_playlist_snapshot(&work_dir, &state, track_idx, done, true)
                    })
                    .await
                    .ok()?;
                    return match committed {
                        PlaylistOutcome::Ready(text) | PlaylistOutcome::WaitHeadOrder(text) => {
                            Some(text)
                        }
                        PlaylistOutcome::Empty => Some(fallback_text),
                    };
                }
            }
            PlaylistOutcome::Empty => {
                if done || Instant::now() >= deadline {
                    return None;
                }
            }
        }
        if !wait_poll_or_disconnect(socket, shutdown, token_cancel).await {
            return None;
        }
    }
}

/// 基于点播完整计划清单 [`VodManifest`] 渲染全片时长 `#EXT-X-PLAYLIST-TYPE:VOD` 列表或多轨 Master Playlist。
fn build_vod_manifest_playlist(
    manifest: &VodManifest,
    work_dir: &Path,
    state: &Arc<Mutex<HlsStreamState>>,
    only_track: Option<usize>,
) -> Option<String> {
    let layout = load_job_layout(work_dir);
    if let Some(t) = only_track {
        let track = manifest.tracks.get(t)?;
        return render_vod_track_playlist(work_dir, state, t, track, "");
    }
    let active_tracks: Vec<usize> = manifest
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| !t.segments.is_empty())
        .map(|(idx, _)| idx)
        .collect();
    if active_tracks.is_empty() {
        return None;
    }
    if active_tracks.len() == 1 {
        let t = active_tracks[0];
        let prefix = format!("track/{t}/");
        return render_vod_track_playlist(work_dir, state, t, &manifest.tracks[t], &prefix);
    }
    let manifest_roles: Vec<(usize, TrackRole)> = manifest
        .tracks
        .iter()
        .enumerate()
        .map(|(idx, t)| {
            let role = if idx == active_tracks[0] {
                TrackRole::Variant
            } else {
                match t.kind {
                    TrackKind::Video => TrackRole::Variant,
                    TrackKind::Audio => TrackRole::Audio,
                    TrackKind::Subtitles => TrackRole::Subtitles,
                }
            };
            (idx, role)
        })
        .collect();
    Some(render_master_playlist(
        &layout,
        &active_tracks,
        None,
        Some(&manifest_roles),
    ))
}

fn render_vod_track_playlist(
    work_dir: &Path,
    state: &Arc<Mutex<HlsStreamState>>,
    track_idx: usize,
    track: &VodTrackManifest,
    uri_prefix: &str,
) -> Option<String> {
    if track.segments.is_empty() {
        return None;
    }
    let track_dir = work_dir.join("tracks").join(track_idx.to_string());
    let segments: Vec<ParsedSegment> = track
        .segments
        .iter()
        .filter_map(|seg| {
            let stem = seg.file_name.strip_suffix(".seg")?;
            Some(ParsedSegment {
                session: 0,
                sequence: seg.sequence,
                discontinuity: seg.discontinuity,
                init_file: seg.init_file.clone(),
                duration_us: seg.duration_us,
                stem: stem.to_owned(),
                path: track_dir.join(&seg.file_name),
            })
        })
        .collect();
    if segments.is_empty() {
        return None;
    }
    let ext = resolve_vod_track_ext(track.kind, &segments, work_dir, state, track_idx);
    Some(render_media_playlist(
        &segments,
        uri_prefix,
        ext,
        PlaylistMode::Vod,
    ))
}

fn resolve_vod_track_ext(
    kind: TrackKind,
    segments: &[ParsedSegment],
    work_dir: &Path,
    state: &Arc<Mutex<HlsStreamState>>,
    track: usize,
) -> &'static str {
    if kind == TrackKind::Subtitles {
        return "vtt";
    }
    if segments.iter().any(|s| s.init_file.is_some()) {
        return "m4s";
    }
    if let Some(&ext) = state
        .lock()
        .expect("HLS 流状态锁不会中毒")
        .ext_cache
        .get(&track)
    {
        return ext;
    }
    // 锁外单次目录枚举嗅探（避免持锁对数千片逐一 stat），有已落盘样本则缓存结果
    if let Some(sample) = scan_track_segments(work_dir, track).into_iter().next() {
        let ext = sniff_standalone_ext(&sample.path);
        state
            .lock()
            .expect("HLS 流状态锁不会中毒")
            .ext_cache
            .insert(track, ext);
        return ext;
    }
    "ts"
}

enum PlaylistOutcome {
    Ready(String),
    WaitHeadOrder(String),
    Empty,
}

fn build_playlist_snapshot(
    work_dir: &Path,
    state: &Arc<Mutex<HlsStreamState>>,
    only_track: Option<usize>,
    done: bool,
    live_or_commit_now: bool,
) -> PlaylistOutcome {
    let layout = load_job_layout(work_dir);
    let track_indices = discover_track_indices(work_dir, &layout);
    if track_indices.is_empty() {
        return PlaylistOutcome::Empty;
    }

    // 请求具体子轨
    if let Some(t) = only_track {
        let role = track_role(&layout, t);
        return build_single_track_playlist(work_dir, state, t, role, "", done, live_or_commit_now);
    }

    // 入口 index.m3u8：单轨直接吐媒体播放列表，多轨吐 Master Playlist
    if track_indices.len() == 1 {
        let t = track_indices[0];
        let role = track_role(&layout, t);
        let prefix = format!("track/{t}/");
        return build_single_track_playlist(
            work_dir,
            state,
            t,
            role,
            &prefix,
            done,
            live_or_commit_now,
        );
    }

    // 多轨时确认主变体轨（0 号轨）已有至少一片可读，避免播放器拉取空子轨报错
    let primary = track_indices[0];
    let primary_segs = scan_track_segments(work_dir, primary);
    if primary_segs.is_empty() {
        return PlaylistOutcome::Empty;
    }
    if !live_or_commit_now
        && !done
        && primary_segs[0].session == 0
        && primary_segs[0].sequence > 0
        && primary_segs.len() < 4
        && !has_locked_start(state, primary)
    {
        let master = render_master_playlist(&layout, &track_indices, Some(work_dir), None);
        return PlaylistOutcome::WaitHeadOrder(master);
    }
    PlaylistOutcome::Ready(render_master_playlist(
        &layout,
        &track_indices,
        Some(work_dir),
        None,
    ))
}

fn has_locked_start(state: &Arc<Mutex<HlsStreamState>>, track: usize) -> bool {
    state
        .lock()
        .ok()
        .is_some_and(|g| g.locked_start.contains_key(&track))
}

fn build_single_track_playlist(
    work_dir: &Path,
    state: &Arc<Mutex<HlsStreamState>>,
    track: usize,
    role: TrackRole,
    uri_prefix: &str,
    done: bool,
    live_or_commit_now: bool,
) -> PlaylistOutcome {
    let all = scan_track_segments(work_dir, track);
    if all.is_empty() {
        return PlaylistOutcome::Empty;
    }

    let mut guard = state.lock().expect("HLS 流状态锁不会中毒");
    let locked = if let Some(&start) = guard.locked_start.get(&track) {
        start
    } else {
        // 点播首播且刚落盘 1~3 片、序号 > 0 时，短暂等待 0 号片落地，防止开播漏掉开头几秒
        let first = (all[0].session, all[0].sequence);
        if !live_or_commit_now && !done && first.0 == 0 && first.1 > 0 && all.len() < 4 {
            let ext = resolve_track_ext(role, &all, &mut guard.ext_cache, track);
            let preview =
                render_media_playlist(&all, uri_prefix, ext, PlaylistMode::Event { ended: done });
            return PlaylistOutcome::WaitHeadOrder(preview);
        }
        guard.locked_start.insert(track, first);
        first
    };

    let selected = select_contiguous_from(&all, locked, done);
    if selected.is_empty() {
        return PlaylistOutcome::Empty;
    }
    let ext = resolve_track_ext(role, &selected, &mut guard.ext_cache, track);
    PlaylistOutcome::Ready(render_media_playlist(
        &selected,
        uri_prefix,
        ext,
        PlaylistMode::Event { ended: done },
    ))
}

/// 从 `locked_start` 起取连续可用分片前缀（防止并发乱序拉片造成空洞跳帧或 `MEDIA-SEQUENCE` 回退）。
/// 下载完成后放开连续截断以完整暴露所有已落盘分片。
fn select_contiguous_from(
    sorted: &[ParsedSegment],
    locked_start: (u32, u64),
    allow_gaps: bool,
) -> Vec<ParsedSegment> {
    let mut out = Vec::new();
    for seg in sorted {
        if (seg.session, seg.sequence) < locked_start {
            continue;
        }
        if let Some(prev) = out.last() {
            let prev: &ParsedSegment = prev;
            let same_group = seg.session == prev.session && seg.discontinuity == prev.discontinuity;
            if !allow_gaps && same_group && seg.sequence > prev.sequence.saturating_add(1) {
                break;
            }
        }
        out.push(seg.clone());
    }
    out
}

fn resolve_track_ext(
    role: TrackRole,
    segments: &[ParsedSegment],
    cache: &mut HashMap<usize, &'static str>,
    track: usize,
) -> &'static str {
    if role == TrackRole::Subtitles {
        return "vtt";
    }
    if segments.iter().any(|s| s.init_file.is_some()) {
        return "m4s";
    }
    if let Some(&ext) = cache.get(&track) {
        return ext;
    }
    let ext = segments
        .first()
        .map(|s| sniff_standalone_ext(&s.path))
        .unwrap_or("ts");
    cache.insert(track, ext);
    ext
}

fn render_media_playlist(
    segments: &[ParsedSegment],
    prefix: &str,
    default_ext: &str,
    mode: PlaylistMode,
) -> String {
    let target = segments
        .iter()
        .map(|s| s.duration_us / 1_000_000 + u64::from(s.duration_us % 1_000_000 >= 500_000))
        .max()
        .unwrap_or(2)
        .max(1);
    let media_seq = segments.first().map_or(0, |s| s.sequence);
    let (playlist_type, ended) = match mode {
        PlaylistMode::Vod => ("VOD", true),
        PlaylistMode::Event { ended } => ("EVENT", ended),
    };
    let mut text = format!(
        "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:{media_seq}\n#EXT-X-PLAYLIST-TYPE:{playlist_type}\n"
    );
    let mut last_group: Option<(u32, u64)> = None;
    let mut last_init: Option<&str> = None;
    for seg in segments {
        let group = (seg.session, seg.discontinuity);
        if let Some(prev) = last_group
            && prev != group
        {
            text.push_str("#EXT-X-DISCONTINUITY\n");
            last_init = None;
        }
        last_group = Some(group);
        if let Some(init_file) = seg.init_file.as_deref()
            && last_init != Some(init_file)
        {
            text.push_str(&format!("#EXT-X-MAP:URI=\"{prefix}{init_file}\"\n"));
            last_init = Some(init_file);
        }
        let ext = if seg.init_file.is_some() {
            "m4s"
        } else {
            default_ext
        };
        let dur_us = seg.duration_us.max(1_000);
        let (secs, micros) = (dur_us / 1_000_000, dur_us % 1_000_000);
        text.push_str(&format!(
            "#EXTINF:{secs}.{micros:06},\n{prefix}seg/{}.{ext}\n",
            seg.stem
        ));
    }
    if ended {
        text.push_str("#EXT-X-ENDLIST\n");
    }
    text
}

fn render_master_playlist(
    layout: &JobLayout,
    tracks: &[usize],
    require_disk_segments_in: Option<&Path>,
    role_overrides: Option<&[(usize, TrackRole)]>,
) -> String {
    let mut text = String::from("#EXTM3U\n#EXT-X-VERSION:6\n");
    let mut has_audio = false;
    let mut has_subs = false;
    let mut audio_n = 0usize;
    let mut subs_n = 0usize;

    for &t in tracks.iter().skip(1) {
        // 磁盘增量模式下，尚无分片的附属轨道暂不挂入，避免播放器拉取空子轨报错
        if let Some(work_dir) = require_disk_segments_in
            && scan_track_segments(work_dir, t).is_empty()
        {
            continue;
        }
        let meta = layout.tracks.iter().find(|m| m.index == t);
        let role = role_overrides
            .and_then(|list| list.iter().find(|(idx, _)| *idx == t).map(|(_, r)| *r))
            .or_else(|| meta.map(|m| m.role))
            .unwrap_or(TrackRole::Audio);
        let (kind_str, group_id, fallback_name) = match role {
            TrackRole::Audio => {
                audio_n += 1;
                has_audio = true;
                ("AUDIO", "audio", format!("audio{audio_n}"))
            }
            TrackRole::Subtitles => {
                subs_n += 1;
                has_subs = true;
                ("SUBTITLES", "subs", format!("subs{subs_n}"))
            }
            TrackRole::Variant => continue,
        };
        let name = meta
            .map(|m| m.name.as_str())
            .filter(|s| !s.is_empty() && !s.contains(['"', '\r', '\n']))
            .unwrap_or(&fallback_name);
        let lang = meta
            .and_then(|m| m.language.as_deref())
            .filter(|s| !s.is_empty() && !s.contains(['"', '\r', '\n']));
        let is_default =
            meta.is_some_and(|m| m.default) || (role == TrackRole::Audio && audio_n == 1);
        let is_forced = meta.is_some_and(|m| m.forced);
        text.push_str(&format!(
            "#EXT-X-MEDIA:TYPE={kind_str},GROUP-ID=\"{group_id}\",NAME=\"{name}\""
        ));
        if let Some(l) = lang {
            text.push_str(&format!(",LANGUAGE=\"{l}\""));
        }
        text.push_str(if is_default {
            ",DEFAULT=YES,AUTOSELECT=YES"
        } else {
            ",DEFAULT=NO,AUTOSELECT=YES"
        });
        if role == TrackRole::Subtitles && is_forced {
            text.push_str(",FORCED=YES");
        }
        text.push_str(&format!(",URI=\"track/{t}/index.m3u8\"\n"));
    }

    let bw = layout.bandwidth.unwrap_or(5_000_000);
    text.push_str(&format!("#EXT-X-STREAM-INF:BANDWIDTH={bw}"));
    if let Some((w, h)) = layout.resolution {
        text.push_str(&format!(",RESOLUTION={w}x{h}"));
    }
    if let Some(codecs) = layout
        .codecs
        .as_deref()
        .filter(|s| !s.is_empty() && !s.contains(['"', '\r', '\n']))
    {
        text.push_str(&format!(",CODECS=\"{codecs}\""));
    }
    if has_audio {
        text.push_str(",AUDIO=\"audio\"");
    }
    if has_subs {
        text.push_str(",SUBTITLES=\"subs\"");
    }
    text.push_str(&format!("\ntrack/{}/index.m3u8\n", tracks[0]));
    text
}

fn load_job_layout(work_dir: &Path) -> JobLayout {
    let Ok(bytes) = fs::read(work_dir.join("job.json")) else {
        return JobLayout::default();
    };
    let Ok(raw) = serde_json::from_slice::<RawJobFile>(&bytes) else {
        return JobLayout::default();
    };
    let Some(sel) = raw.selection.as_ref().and_then(|v| v.as_object()) else {
        return JobLayout::default();
    };
    let mut layout = JobLayout::default();
    if let Some(variant) = sel
        .get("variant")
        .and_then(|v| serde_json::from_value::<RawVariant>(v.clone()).ok())
    {
        layout.bandwidth = variant.bandwidth;
        layout.resolution = variant.resolution.map(|r| (r.width, r.height));
        layout.codecs = variant.codecs;
    }

    let audio_list: Vec<RawRendition> = match sel.get("audio") {
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| serde_json::from_value::<RawRendition>(v.clone()).ok())
            .collect(),
        Some(obj @ serde_json::Value::Object(_)) => {
            serde_json::from_value::<RawRendition>(obj.clone())
                .into_iter()
                .collect()
        }
        _ => Vec::new(),
    };
    let subtitle_list: Vec<RawRendition> = match sel.get("subtitles") {
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| serde_json::from_value::<RawRendition>(v.clone()).ok())
            .collect(),
        _ => Vec::new(),
    };
    let muxed_audio = sel
        .get("muxed_audio")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(audio_list.is_empty());
    let has_variant_track = !raw.audio_only || muxed_audio || audio_list.is_empty();

    let mut next_idx = 0usize;
    if has_variant_track {
        layout.tracks.push(TrackMeta {
            index: next_idx,
            role: TrackRole::Variant,
            name: "video".to_owned(),
            language: None,
            default: true,
            forced: false,
        });
        next_idx += 1;
    }
    for (i, a) in audio_list.into_iter().enumerate() {
        let fallback = a
            .language
            .clone()
            .unwrap_or_else(|| format!("Audio {}", i + 1));
        layout.tracks.push(TrackMeta {
            index: next_idx,
            role: TrackRole::Audio,
            name: a.name.unwrap_or(fallback),
            language: a.language,
            default: a.default,
            forced: a.forced,
        });
        next_idx += 1;
    }
    for (i, s) in subtitle_list.into_iter().enumerate() {
        let fallback = s
            .language
            .clone()
            .unwrap_or_else(|| format!("Subtitle {}", i + 1));
        layout.tracks.push(TrackMeta {
            index: next_idx,
            role: TrackRole::Subtitles,
            name: s.name.unwrap_or(fallback),
            language: s.language,
            default: s.default,
            forced: s.forced,
        });
        next_idx += 1;
    }
    layout
}

fn track_role(layout: &JobLayout, track: usize) -> TrackRole {
    layout
        .tracks
        .iter()
        .find(|m| m.index == track)
        .map_or(TrackRole::Variant, |m| m.role)
}

fn discover_track_indices(work_dir: &Path, layout: &JobLayout) -> Vec<usize> {
    let tracks_dir = work_dir.join("tracks");
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(&tracks_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && let Ok(idx) = name.parse::<usize>()
                && idx.to_string() == name
                && entry.path().is_dir()
            {
                found.push(idx);
            }
        }
    }
    if found.is_empty() && !layout.tracks.is_empty() {
        return layout.tracks.iter().map(|t| t.index).collect();
    }
    found.sort_unstable();
    found
}

fn scan_track_segments(work_dir: &Path, track: usize) -> Vec<ParsedSegment> {
    let dir = work_dir.join("tracks").join(track.to_string());
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut by_key: BTreeMap<(u32, u64), ParsedSegment> = BTreeMap::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let path = entry.path();
        if let Some(parsed) = parse_segment_name(&name, path) {
            by_key
                .entry((parsed.session, parsed.sequence))
                .or_insert(parsed);
        }
    }
    by_key.into_values().collect()
}

fn is_16_hex(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_init_name(name: &str) -> bool {
    name.strip_prefix("init-")
        .and_then(|s| s.strip_suffix(".mp4"))
        .is_some_and(is_16_hex)
}

fn parse_segment_name(file_name: &str, path: PathBuf) -> Option<ParsedSegment> {
    let stem = file_name.strip_suffix(".seg")?;
    let mut parts = stem.split('-');
    let session_s = parts.next()?;
    let start_s = parts.next()?;
    let seq_s = parts.next()?;
    let disc_s = parts.next()?;
    let init_s = parts.next()?;
    let dur_s = parts.next()?;
    let id_s = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let session: u32 = session_s.parse().ok()?;
    if session.to_string() != session_s {
        return None;
    }
    if start_s != "fresh" {
        let after_s = start_s.strip_prefix("after")?;
        let after: u64 = after_s.parse().ok()?;
        if after.to_string() != after_s {
            return None;
        }
    }
    let sequence: u64 = seq_s.parse().ok()?;
    if sequence.to_string() != seq_s {
        return None;
    }
    let discontinuity: u64 = disc_s.parse().ok()?;
    if discontinuity.to_string() != disc_s {
        return None;
    }
    let init_file = if init_s == "none" {
        None
    } else if is_16_hex(init_s) {
        Some(format!("init-{init_s}.mp4"))
    } else {
        return None;
    };
    let duration_us: u64 = dur_s.parse().ok()?;
    if duration_us.to_string() != dur_s {
        return None;
    }
    if !is_16_hex(id_s) {
        return None;
    }
    Some(ParsedSegment {
        session,
        sequence,
        discontinuity,
        init_file,
        duration_us,
        stem: stem.to_owned(),
        path,
    })
}

fn sniff_standalone_ext(path: &Path) -> &'static str {
    let Ok(mut file) = File::open(path) else {
        return "ts";
    };
    let mut buf = [0u8; 512];
    let Ok(n) = file.read(&mut buf) else {
        return "ts";
    };
    let data = &buf[..n];
    if data.first() == Some(&0x47) && (data.len() <= 188 || data.get(188) == Some(&0x47)) {
        return "ts";
    }
    if data.starts_with(b"ID3") {
        // ID3 标签后可能是 ADTS AAC 或 MP3，粗判以 mp3 / aac
        return if data.len() >= 10 {
            let tag_size = (((data[6] & 0x7f) as usize) << 21)
                | (((data[7] & 0x7f) as usize) << 14)
                | (((data[8] & 0x7f) as usize) << 7)
                | ((data[9] & 0x7f) as usize);
            let off = 10 + tag_size;
            if data.get(off) == Some(&0xff) && data.get(off + 1).is_some_and(|b| (b & 0xf6) == 0xf0)
            {
                "aac"
            } else {
                "mp3"
            }
        } else {
            "mp3"
        };
    }
    if data.len() >= 2 && data[0] == 0xff && (data[1] & 0xf6) == 0xf0 {
        return "aac";
    }
    if data.len() >= 2 && data[0] == 0xff && (data[1] & 0xe0) == 0xe0 {
        return "mp3";
    }
    if data.len() >= 2 && data[0] == 0x0b && data[1] == 0x77 {
        return "ac3";
    }
    "ts"
}

fn mime_for_hls_ext(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "m3u8" => "application/vnd.apple.mpegurl",
        "ts" => "video/mp2t",
        "m4s" => "video/iso.segment",
        "mp4" => "video/mp4",
        "vtt" => "text/vtt; charset=utf-8",
        "aac" => "audio/aac",
        "mp3" => "audio/mpeg",
        "ac3" | "eac3" => "audio/ac3",
        _ => "application/octet-stream",
    }
}

/// 严格校验相对路径并只读托管成品静态 HLS 目录文件（防止 `..`、绝对路径、反斜杠与符号链接逃逸）。
async fn serve_static_hls_file(
    socket: &mut TcpStream,
    root: &Path,
    rel_path: &str,
    range_header: Option<&str>,
    head_only: bool,
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> std::io::Result<()> {
    let Some(safe_path) = resolve_safe_subpath(root, rel_path) else {
        return write_404(socket).await;
    };
    let ext = safe_path.extension().and_then(|e| e.to_str()).unwrap_or("");
    serve_disk_file(
        socket,
        DiskFileServe {
            path: &safe_path,
            mime: mime_for_hls_ext(ext),
            range_header,
            head_only,
        },
        shutdown,
        token_cancel,
    )
    .await
}

fn resolve_safe_subpath(root: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.contains('\\') || rel.contains('\0') {
        return None;
    }
    let mut joined = root.to_path_buf();
    let mut depth = 0usize;
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(part) => {
                joined.push(part);
                depth += 1;
                if depth > 4 {
                    return None;
                }
            }
            _ => return None,
        }
    }
    if depth == 0 {
        return None;
    }
    // 校验每一级中间路径都不是符号链接
    let mut cur = root.to_path_buf();
    for comp in Path::new(rel).components() {
        if let Component::Normal(part) = comp {
            cur.push(part);
            let meta = fs::symlink_metadata(&cur).ok()?;
            if meta.file_type().is_symlink() {
                return None;
            }
        }
    }
    Some(joined)
}

/// 可中断写出：在服务关闭或令牌吊销时立刻中止阻塞写操作，防止慢连接滞留占用并发名额。
async fn write_all_cancellable(
    socket: &mut TcpStream,
    buf: &[u8],
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> std::io::Result<bool> {
    if shutdown.is_cancelled() || token_cancel.is_cancelled() {
        return Ok(false);
    }
    tokio::select! {
        biased;
        () = shutdown.cancelled() => Ok(false),
        () = token_cancel.cancelled() => Ok(false),
        res = socket.write_all(buf) => res.map(|()| true),
    }
}

async fn flush_cancellable(
    socket: &mut TcpStream,
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> std::io::Result<()> {
    if shutdown.is_cancelled() || token_cancel.is_cancelled() {
        return Ok(());
    }
    tokio::select! {
        biased;
        () = shutdown.cancelled() => Ok(()),
        () = token_cancel.cancelled() => Ok(()),
        res = socket.flush() => res,
    }
}

async fn serve_disk_file(
    socket: &mut TcpStream,
    file: DiskFileServe<'_>,
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> std::io::Result<()> {
    let DiskFileServe {
        path,
        mime,
        range_header,
        head_only,
    } = file;
    let check_path = path.to_path_buf();
    let meta = tokio::task::spawn_blocking(move || {
        let f = open_no_follow(&check_path)?;
        let m = f.metadata()?;
        if !m.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "非普通文件",
            ));
        }
        Ok(m.len())
    })
    .await
    .ok()
    .and_then(Result::ok);

    let Some(total) = meta else {
        return write_404(socket).await;
    };
    let parsed = parse_range_header(range_header, total);
    let (status_line, start, end, content_range) = match parsed {
        ParsedRange::Full => {
            if total == 0 {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: 0\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
                );
                if write_all_cancellable(socket, head.as_bytes(), shutdown, token_cancel).await? {
                    flush_cancellable(socket, shutdown, token_cancel).await?;
                }
                return Ok(());
            }
            ("HTTP/1.1 200 OK", 0, total - 1, None)
        }
        ParsedRange::Partial { start, end } => (
            "HTTP/1.1 206 Partial Content",
            start,
            end,
            Some(format!("bytes {start}-{end}/{total}")),
        ),
        ParsedRange::Unsatisfiable => {
            return write_simple_response(
                socket,
                416,
                "Range Not Satisfiable",
                &[("Content-Range", format!("bytes */{total}"))],
            )
            .await;
        }
    };
    let content_length = end - start + 1;
    let mut head = format!(
        "{status_line}\r\nContent-Type: {mime}\r\nContent-Length: {content_length}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nConnection: close\r\n"
    );
    if let Some(cr) = content_range {
        head.push_str("Content-Range: ");
        head.push_str(&cr);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    if !write_all_cancellable(socket, head.as_bytes(), shutdown, token_cancel).await? {
        return Ok(());
    }
    if head_only {
        return flush_cancellable(socket, shutdown, token_cancel).await;
    }
    let mut pos = start;
    while pos <= end {
        if shutdown.is_cancelled() || token_cancel.is_cancelled() {
            return Ok(());
        }
        let to_read = (end - pos + 1).min(HLS_CHUNK_BYTES as u64) as usize;
        let read_path = path.to_path_buf();
        let read_pos = pos;
        let chunk =
            tokio::task::spawn_blocking(move || read_file_slice(&read_path, read_pos, to_read))
                .await
                .ok()
                .and_then(Result::ok);
        let Some(bytes) = chunk else {
            return Ok(());
        };
        if bytes.is_empty() {
            return Ok(());
        }
        if !write_all_cancellable(socket, &bytes, shutdown, token_cancel).await? {
            return Ok(());
        }
        pos += bytes.len() as u64;
    }
    flush_cancellable(socket, shutdown, token_cancel).await
}

async fn write_m3u8_response(
    socket: &mut TcpStream,
    body: &str,
    head_only: bool,
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> std::io::Result<()> {
    let bytes = body.as_bytes();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    if !write_all_cancellable(socket, head.as_bytes(), shutdown, token_cancel).await? {
        return Ok(());
    }
    if !head_only && !write_all_cancellable(socket, bytes, shutdown, token_cancel).await? {
        return Ok(());
    }
    flush_cancellable(socket, shutdown, token_cancel).await
}

async fn write_404(socket: &mut TcpStream) -> std::io::Result<()> {
    write_simple_response(socket, 404, "Not Found", &[]).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_name_and_contiguous_prefix_behave_deterministically() {
        let valid = "0-fresh-12-0-none-4004000-4b609d7c2bbb3db0.seg";
        let parsed = parse_segment_name(valid, PathBuf::from(valid)).unwrap();
        assert_eq!(parsed.session, 0);
        assert_eq!(parsed.sequence, 12);
        assert_eq!(parsed.discontinuity, 0);
        assert_eq!(parsed.init_file, None);
        assert_eq!(parsed.duration_us, 4_004_000);
        assert_eq!(parsed.stem, "0-fresh-12-0-none-4004000-4b609d7c2bbb3db0");

        assert!(
            parse_segment_name(
                "0-fresh-12-0-none-4004000-4b609d7c2bbb3db0.seg.part",
                PathBuf::new()
            )
            .is_none()
        );
        assert!(
            parse_segment_name(
                "0-fresh-01-0-none-4004000-4b609d7c2bbb3db0.seg",
                PathBuf::new()
            )
            .is_none()
        );
        assert!(is_valid_init_name("init-0123456789abcdef.mp4"));
        assert!(!is_valid_init_name("init-../bad.mp4"));

        let seg = |seq: u64| ParsedSegment {
            session: 0,
            sequence: seq,
            discontinuity: 0,
            init_file: None,
            duration_us: 4_000_000,
            stem: format!("0-fresh-{seq}-0-none-4000000-0123456789abcdef"),
            path: PathBuf::new(),
        };
        let list = vec![seg(0), seg(1), seg(2), seg(4), seg(5)];
        // 锁定起点 1 且不允许空洞时：绝不回吐 0，且在缺失 3 处截断
        let got = select_contiguous_from(&list, (0, 1), false);
        assert_eq!(
            got.iter().map(|s| s.sequence).collect::<Vec<_>>(),
            vec![1, 2]
        );
        // 完成后允许暴露全部 >= 锁定起点 的分片
        let finished = select_contiguous_from(&list, (0, 1), true);
        assert_eq!(
            finished.iter().map(|s| s.sequence).collect::<Vec<_>>(),
            vec![1, 2, 4, 5]
        );
    }

    #[test]
    fn safe_subpath_rejects_traversal_and_escapes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.m3u8"), "#EXTM3U\n").unwrap();
        assert!(resolve_safe_subpath(dir.path(), "index.m3u8").is_some());
        assert!(resolve_safe_subpath(dir.path(), "../secret").is_none());
        assert!(resolve_safe_subpath(dir.path(), "/etc/passwd").is_none());
        assert!(resolve_safe_subpath(dir.path(), "a\\b.ts").is_none());
        assert!(resolve_safe_subpath(dir.path(), "").is_none());
    }
}
