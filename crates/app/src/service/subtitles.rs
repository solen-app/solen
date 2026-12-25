//! 对身份可核实的已完成视频零视频流量追加/补齐字幕轨。
//!
//! 全程仅拉取入口清单与所选字幕分片，绝不向视频或音频分片发起任何网络请求（视频数据网络流量严格为 0 字节），
//! 原已完成视频成品只读核验、绝不覆盖或破坏，写出的外挂 `.srt` 经原子落盘并纳入 `MediaSummary::sidecar_files`
//! 统一管理（完成页展示与「连同文件一起删除」同步清理）。

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use hs_m3u8_core::hls::{Preference, Renditions, VariantChoice};
use hs_m3u8_core::remux::Container;
use hs_m3u8_core::{
    CookieHeader, CookieStore, JobRequest, MergedFile, OutputOptions, Source, SubtitleFileFormat,
    SubtitleOutput, Target, Url,
};
use tempfile::TempDir;

use super::{Event, Shared, lock};
use crate::{
    Error, HlsSpec, OutputSpec, Status, SubtitleDelivery, SubtitleOutcome, Task, TaskId, store,
};

/// 入口清单拉取字节上限（8 MiB，远高于普通主播放列表，防止异常大响应耗尽内存）。
const MANIFEST_FETCH_LIMIT: u64 = 8 * 1024 * 1024;

/// 48 kHz 单声道 AAC-LC 静音 ADTS 帧（7 字节 ADTS 头 + 6 字节合法静音 payload = 13 字节，1024 采样 ≈ 21.333 ms）。
const SILENT_AAC_ADTS_FRAME: [u8; 13] = [
    0xFF, 0xF1, 0x4C, 0x40, 0x01, 0xBF, 0xFC, 0x01, 0x40, 0x20, 0x07, 0xF6, 0x00,
];
/// 每个 1 秒占位音频分片包含的 ADTS 帧数（47 × 1024 / 48000 ≈ 1.002667 s）。
const FRAMES_PER_SECOND: usize = 47;
/// 占位音频最长秒数上限（防止异常元数据导致无限生成本地文件；覆盖 24 小时点播）。
const MAX_PLACEHOLDER_SECONDS: u64 = 24 * 3600;

/// 对已完成视频追加/补齐字幕的请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendSubtitles {
    /// 选中的字幕轨序号（对应来源主清单中 `MasterInfo::subtitles` 的下标，至少 1 条）。
    pub subtitles: Vec<usize>,
    /// 字幕交付方式（当前单文件成品仅支持 `SubtitleDelivery::SidecarSrt`）。
    pub delivery: SubtitleDelivery,
}

/// 零视频流量补字幕的结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendSubtitlesOutcome {
    /// 本次新写出的外挂字幕文件绝对路径。
    pub subtitle_files: Vec<PathBuf>,
    /// 本次写入的总字幕条数（cue 数）。
    pub cues: usize,
    /// 本次解析/对齐时丢弃的损坏或越界 cue 数。
    pub discarded_cues: u64,
    /// 元数据已更新的任务快照。
    pub task: Box<Task>,
}

/// 仅对任务原始清单同源主机提供只读内存 Cookie（严格匹配 scheme，不向重定向第三方或明文降级连接发送）。
struct ScopedCookies {
    host: String,
    secure: bool,
    header: String,
}

impl CookieStore for ScopedCookies {
    fn cookies(&self, url: &Url) -> Option<CookieHeader> {
        let host = url.host_str()?;
        if !host.eq_ignore_ascii_case(&self.host) {
            return None;
        }
        if self.secure && url.scheme() != "https" {
            return None;
        }
        CookieHeader::new(&self.header).ok()
    }

    fn set_cookies(&self, _url: &Url, _headers: &[&str]) {}
}

struct AppendSubtitlesGuard {
    id: TaskId,
    shared: Arc<Shared>,
}

impl Drop for AppendSubtitlesGuard {
    fn drop(&mut self) {
        lock(&self.shared.appending_subtitles).remove(&self.id);
    }
}

impl Shared {
    /// 对身份可核实的已完成点播视频追加/补齐字幕轨（视频数据网络请求严格为 0 字节）。
    pub(super) async fn append_subtitles(
        self: &Arc<Self>,
        id: TaskId,
        req: AppendSubtitles,
    ) -> Result<AppendSubtitlesOutcome, Error> {
        if req.subtitles.is_empty() {
            return Err(Error::InvalidInput("请至少选择一条字幕轨".to_owned()));
        }
        let mut unique = HashSet::with_capacity(req.subtitles.len());
        for &idx in &req.subtitles {
            if !unique.insert(idx) {
                return Err(Error::InvalidInput("不能重复选择同一条字幕轨".to_owned()));
            }
        }
        if req.delivery != SubtitleDelivery::SidecarSrt {
            return Err(Error::InvalidInput(
                "当前零流量补字幕仅支持外挂 .srt 字幕，请勿修改已封装视频文件".to_owned(),
            ));
        }

        let (_guard, task, proxy, headers) = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            if lock(&self.running).contains_key(&id) {
                return Err(Error::Running(id));
            }
            if lock(&self.discarding).contains(&id) {
                return Err(Error::Discarding(id));
            }
            if !lock(&self.appending_subtitles).insert(id) {
                return Err(Error::Running(id));
            }
            let guard = AppendSubtitlesGuard {
                id,
                shared: Arc::clone(self),
            };
            let task = self.task_in(&mut store, id)?;
            let settings = store::settings(&store.transaction()?)?;
            let proxy = task.proxy.effective(settings.proxy);
            let headers = self.effective_headers(id, &task.spec.url, &task.spec.headers);
            (guard, task, proxy, headers)
        };

        if task.status != Status::Done {
            return Err(Error::NotFinished(id));
        }
        let Some(hls) = task.spec.hls() else {
            return Err(Error::NotHls(id));
        };
        if hls.live {
            return Err(Error::InvalidInput("直播任务不支持零流量补字幕".to_owned()));
        }
        let primary_video = primary_merged_output(hls).ok_or_else(|| {
            Error::InvalidInput("仅支持对已完成的合并视频文件（MP4 / MKV）追加外挂字幕".to_owned())
        })?;
        let finished = task.result.as_ref().ok_or(Error::NotFinished(id))?;
        verify_existing_video_identity(&primary_video, finished.bytes, finished.segment_bytes)?;

        // 1. 仅拉取入口清单本身（0 字节视频/音频分片请求）
        let mut fetch_source = Source::new(task.spec.url.clone());
        fetch_source.http.headers.clone_from(&headers);
        fetch_source.http.proxy = proxy.clone();
        let fetched = self
            .engine
            .fetch(&fetch_source, MANIFEST_FETCH_LIMIT)
            .await?;
        let manifest_text = std::str::from_utf8(&fetched.body)
            .map_err(|_| Error::InvalidInput("来源清单不是有效的 UTF-8 文本".to_owned()))?;

        // 2. 用本地入口清单 + 原 URL 基准核验变体身份（不发起任何子清单或视频分片请求）
        let scratch = TempDir::new().map_err(|cause| Error::Io {
            action: crate::IoAction::Create,
            path: std::env::temp_dir(),
            cause,
        })?;
        let is_hls = manifest_text
            .trim_start_matches('\u{feff}')
            .trim_start()
            .starts_with("#EXTM3U");
        let entry_name = if is_hls { "origin.m3u8" } else { "origin.mpd" };
        let origin_path = scratch.path().join(entry_name);
        std::fs::write(&origin_path, &fetched.body).map_err(|cause| Error::Io {
            action: crate::IoAction::Create,
            path: origin_path.clone(),
            cause,
        })?;
        let origin_file_url = Url::from_file_path(&origin_path)
            .map_err(|()| Error::InvalidInput("无法构造本地临时清单地址".to_owned()))?;
        let mut verify_source = Source::new(origin_file_url);
        verify_source.preference = Preference {
            variant: Preference::from(&hls.preference).variant,
            audio: Renditions::Default,
            subtitles: Renditions::None,
        };
        let Some(master) = self
            .engine
            .list_tracks_local(&verify_source, Some(fetched.url.clone()))
            .await?
        else {
            return Err(Error::InvalidInput(
                "来源不是包含可选字幕的主清单".to_owned(),
            ));
        };

        let subtitle_group = master.selected.variant.subtitle_group.as_deref();
        let mut selected_subs = Vec::with_capacity(req.subtitles.len());
        for &sub_idx in &req.subtitles {
            let info = master
                .subtitles
                .get(sub_idx)
                .ok_or_else(|| Error::InvalidInput("字幕轨序号超出范围".to_owned()))?;
            if subtitle_group != Some(info.group.as_str()) {
                return Err(Error::InvalidInput("所选视频画质不包含该字幕轨".to_owned()));
            }
            selected_subs.push(info.clone());
        }

        // 3. 构造零视频流量本地占位清单（本地静音 AAC 分片 + 远程绝对化字幕 URL）
        if !is_hls {
            return Err(Error::InvalidInput(
                "当前零流量补字幕暂仅支持 HLS 主播放列表字幕轨".to_owned(),
            ));
        }
        let target_secs = placeholder_duration_secs(finished.duration, hls.clip);
        let local_master = build_zero_video_hls_workspace(
            scratch.path(),
            manifest_text,
            &fetched.url,
            &req.subtitles,
            target_secs,
        )?;

        let local_master_url = Url::from_file_path(&local_master)
            .map_err(|()| Error::InvalidInput("无法构造本地占位清单地址".to_owned()))?;
        // 解析本地占位清单并以显式 `Renditions::These` 点名全部所选字幕，确保不支持格式明确报错而非静默跳过
        let local_probe_source = Source::new(local_master_url.clone());
        let Some(local_master_info) = self
            .engine
            .list_tracks_local(&local_probe_source, None)
            .await?
        else {
            return Err(Error::InvalidInput("本地占位清单格式无效".to_owned()));
        };
        if local_master_info.subtitles.len() != selected_subs.len() {
            return Err(Error::InvalidInput(
                "本地占位清单中的字幕轨数量与所选不一致".to_owned(),
            ));
        }
        let explicit_subs = Renditions::These(
            local_master_info
                .subtitles
                .iter()
                .map(hs_m3u8_core::SubtitleInfo::choice)
                .collect(),
        );

        let mut sub_source = Source::new(local_master_url);
        sub_source.preference = Preference {
            variant: VariantChoice::Best,
            audio: Renditions::Default,
            subtitles: explicit_subs,
        };
        sub_source.http.proxy = proxy;
        let (safe_headers, cookie_header) = split_headers_for_local_manifest(&headers);
        sub_source.http.headers = safe_headers;
        // Cookie 严格绑定任务原始清单源（绝不绑定重定向后的第三方主机或明文降级协议）
        if let Some(cookie) = cookie_header
            && let Some(host) = task.spec.url.host_str()
        {
            sub_source.http.cookies = Some(Arc::new(ScopedCookies {
                host: host.to_owned(),
                secure: task.spec.url.scheme() == "https",
                header: cookie,
            }));
        }

        let stub_output = scratch.path().join("stub.mkv");
        let mut out_opts = OutputOptions::new(Target::File(MergedFile {
            path: stub_output,
            container: Container::Matroska,
        }));
        out_opts.work_dir = Some(scratch.path().join("stub.hsdl"));
        out_opts.overwrite = true;
        out_opts.subtitles = SubtitleOutput {
            embed: false,
            files: Some(SubtitleFileFormat::Srt),
        };
        let mut job_req = JobRequest::new(sub_source, out_opts);
        job_req.live = None;
        job_req.clip = hls.clip.map(Into::into);

        // 4. 经由 hs-m3u8-core 执行完整字幕拉取、解密、TTML/fMP4 转换、时间戳与 clip 对齐
        let output = self.engine.start_local(job_req, None)?.wait().await?;
        if output.subtitle_files.is_empty() {
            return Err(Error::InvalidInput(
                "未能从所选字幕轨生成有效字幕内容".to_owned(),
            ));
        }
        if output.subtitle_files.len() != selected_subs.len() {
            return Err(Error::InvalidInput(format!(
                "所选 {} 条字幕仅成功生成 {} 条，请检查是否存在不支持或为空的字幕轨",
                selected_subs.len(),
                output.subtitle_files.len()
            )));
        }

        // 5. 原子排他落盘外挂 .srt 至成品同目录，绝不覆盖原视频或任何已有文件
        let final_files = install_sidecar_subtitles(&primary_video, &output.subtitle_files)?;
        let total_cues: usize = output.subtitle_files.iter().map(|f| f.cues).sum();
        let total_discarded: u64 = output.subtitle_files.iter().map(|f| f.discarded_cues).sum();

        // 6. 原子更新任务 MediaSummary 并广播 Event::Changed；写库失败时回滚清理本次新落盘文件
        let updated = {
            let mut store = lock(&self.store);
            let write_res = self.write_in(&mut store, |tx| {
                let current = store::get(tx, id)?.ok_or(Error::NotFound(id))?;
                if current.status != Status::Done {
                    return Err(Error::NotFinished(id));
                }
                let mut media = current
                    .result
                    .as_ref()
                    .and_then(|r| r.media.as_deref())
                    .cloned()
                    .unwrap_or_default();
                for path in &final_files {
                    if !media.sidecar_files.contains(path) {
                        media.sidecar_files.push(path.clone());
                    }
                }
                for (info, written) in selected_subs.iter().zip(&output.subtitle_files) {
                    let outcome = SubtitleOutcome::Produced {
                        embedded_codec: None,
                        sidecar_format: Some("srt".to_owned()),
                        language: info.language.clone(),
                        cues: Some(written.cues),
                    };
                    if matches!(
                        media.subtitle,
                        SubtitleOutcome::None | SubtitleOutcome::Unknown
                    ) {
                        media.subtitle = outcome.clone();
                    }
                    media.subtitle_tracks.push(outcome);
                }
                if total_discarded > 0 {
                    media
                        .unpreserved
                        .push(crate::UnpreservedItem::DiscardedCues {
                            count: total_discarded,
                        });
                }
                store::update_media_summary(tx, id, &media, None)?;
                store::get(tx, id)?.ok_or(Error::NotFound(id))
            });
            match write_res {
                Ok(task) => task,
                Err(error) => {
                    for path in &final_files {
                        let _ = std::fs::remove_file(path);
                    }
                    return Err(error);
                }
            }
        };
        self.events.send(Event::Changed {
            task: Box::new(updated.clone()),
        });

        Ok(AppendSubtitlesOutcome {
            subtitle_files: final_files,
            cues: total_cues,
            discarded_cues: total_discarded,
            task: Box::new(updated),
        })
    }
}

fn primary_merged_output(hls: &HlsSpec) -> Option<PathBuf> {
    match &hls.output {
        OutputSpec::Mp4(path) | OutputSpec::Matroska(path) | OutputSpec::Both { mp4: path, .. } => {
            Some(path.clone())
        }
        OutputSpec::Hls(_) => None,
    }
}

fn verify_existing_video_identity(
    path: &Path,
    expected_bytes: u64,
    segment_bytes: bool,
) -> Result<(), Error> {
    let meta = std::fs::symlink_metadata(path).map_err(|cause| Error::Io {
        action: crate::IoAction::Check,
        path: path.to_path_buf(),
        cause,
    })?;
    if !meta.file_type().is_file() {
        return Err(Error::InvalidInput(format!(
            "已完成视频不存在或不是普通文件：{}",
            path.display()
        )));
    }
    if !segment_bytes && meta.len() != expected_bytes {
        return Err(Error::InvalidInput(format!(
            "磁盘视频文件大小（{} 字节）与任务记录（{expected_bytes} 字节）不符，无法核实身份",
            meta.len()
        )));
    }
    Ok(())
}

fn placeholder_duration_secs(
    finished_duration: Option<Duration>,
    clip: Option<crate::ClipRange>,
) -> u64 {
    let finished_secs = finished_duration.map_or(0, |d| d.as_secs().saturating_add(2));
    let needed = match clip {
        Some(c) => {
            let from_end = c.end.map_or(0, |e| e.as_secs().saturating_add(2));
            // 开放结尾裁切（start..None）时，成品时长是从 start 往后算的，占位总长必须覆盖 start + finished_duration
            let from_start_plus_finished = c
                .start
                .as_secs()
                .saturating_add(finished_secs.max(10))
                .saturating_add(2);
            from_end.max(from_start_plus_finished)
        }
        None => finished_secs,
    };
    needed.clamp(4, MAX_PLACEHOLDER_SECONDS)
}

fn split_headers_for_local_manifest(
    headers: &[(String, String)],
) -> (Vec<(String, String)>, Option<String>) {
    let mut safe = Vec::with_capacity(headers.len());
    let mut cookie = None;
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("cookie") {
            cookie = Some(value.clone());
            continue;
        }
        if name.eq_ignore_ascii_case("authorization") {
            continue;
        }
        safe.push((name.clone(), value.clone()));
    }
    (safe, cookie)
}

/// 构造单个带 RFC 8216 3.4 90kHz 时间戳的 1 秒静音打包 AAC 分片（纯本地字节，零网络请求）。
fn build_silent_aac_segment(start_sec: u64) -> Vec<u8> {
    let pts_90k: u64 = (start_sec.saturating_mul(90_000)) & ((1u64 << 33) - 1);
    let owner = b"com.apple.streaming.transportStreamTimestamp\0";
    let priv_payload_len = owner.len() + 8;
    let frame_total_len = 10 + priv_payload_len;
    let mut out =
        Vec::with_capacity(10 + frame_total_len + SILENT_AAC_ADTS_FRAME.len() * FRAMES_PER_SECOND);
    // ID3v2.3 header
    out.extend_from_slice(b"ID3\x03\x00\x00");
    out.extend_from_slice(&encode_syncsafe_u32(frame_total_len as u32));
    // PRIV frame
    out.extend_from_slice(b"PRIV");
    out.extend_from_slice(&(priv_payload_len as u32).to_be_bytes());
    out.extend_from_slice(&[0x00, 0x00]);
    out.extend_from_slice(owner);
    out.extend_from_slice(&pts_90k.to_be_bytes());
    for _ in 0..FRAMES_PER_SECOND {
        out.extend_from_slice(&SILENT_AAC_ADTS_FRAME);
    }
    out
}

fn encode_syncsafe_u32(val: u32) -> [u8; 4] {
    [
        ((val >> 21) & 0x7F) as u8,
        ((val >> 14) & 0x7F) as u8,
        ((val >> 7) & 0x7F) as u8,
        (val & 0x7F) as u8,
    ]
}

fn build_zero_video_hls_workspace(
    dir: &Path,
    origin_m3u8: &str,
    base_url: &Url,
    selected_indices: &[usize],
    duration_secs: u64,
) -> Result<PathBuf, Error> {
    let mut sub_lines: Vec<String> = Vec::new();
    for raw_line in origin_m3u8.lines() {
        let line = raw_line.trim();
        if let Some(attrs) = line.strip_prefix("#EXT-X-MEDIA:")
            && hls_attr_value(attrs, "TYPE").is_some_and(|t| t.eq_ignore_ascii_case("SUBTITLES"))
        {
            sub_lines.push(line.to_owned());
        }
    }

    let mut chosen_media_lines = Vec::with_capacity(selected_indices.len());
    for &idx in selected_indices {
        let raw = sub_lines.get(idx).ok_or_else(|| {
            Error::InvalidInput("无法在来源主播放列表中定位所选字幕声明".to_owned())
        })?;
        let rewritten = rewrite_hls_subtitle_media_line(raw, base_url)?;
        chosen_media_lines.push(rewritten);
    }

    // 写出本地静音占位音频分片与 placeholder.m3u8
    let mut media_playlist = String::from(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n",
    );
    for sec in 0..duration_secs {
        let seg_name = format!("p{sec}.aac");
        let seg_path = dir.join(&seg_name);
        std::fs::write(&seg_path, build_silent_aac_segment(sec)).map_err(|cause| Error::Io {
            action: crate::IoAction::Create,
            path: seg_path,
            cause,
        })?;
        media_playlist.push_str("#EXTINF:1.002667,\n");
        media_playlist.push_str(&seg_name);
        media_playlist.push('\n');
    }
    media_playlist.push_str("#EXT-X-ENDLIST\n");
    let placeholder_m3u8 = dir.join("placeholder.m3u8");
    std::fs::write(&placeholder_m3u8, media_playlist).map_err(|cause| Error::Io {
        action: crate::IoAction::Create,
        path: placeholder_m3u8,
        cause,
    })?;

    let mut master = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
    for line in chosen_media_lines {
        master.push_str(&line);
        master.push('\n');
    }
    master.push_str("#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"mp4a.40.2\",SUBTITLES=\"subs\"\n");
    master.push_str("placeholder.m3u8\n");

    let master_path = dir.join("master.m3u8");
    std::fs::write(&master_path, master).map_err(|cause| Error::Io {
        action: crate::IoAction::Create,
        path: master_path.clone(),
        cause,
    })?;
    Ok(master_path)
}

fn rewrite_hls_subtitle_media_line(raw_line: &str, base_url: &Url) -> Result<String, Error> {
    let attrs = raw_line
        .strip_prefix("#EXT-X-MEDIA:")
        .ok_or_else(|| Error::InvalidInput("字幕声明格式无效".to_owned()))?;
    let pairs = parse_hls_attrs(attrs);
    let uri_raw = pairs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("URI"))
        .map(|(_, v)| v.trim_matches('"'))
        .filter(|v| !v.is_empty())
        .ok_or_else(|| Error::InvalidInput("所选字幕缺少 URI".to_owned()))?;
    let resolved = base_url
        .join(uri_raw)
        .map_err(|_| Error::InvalidInput("所选字幕 URI 无法解析".to_owned()))?;
    if !matches!(resolved.scheme(), "http" | "https") {
        return Err(Error::InvalidInput(
            "所选字幕 URI 仅允许 HTTP 或 HTTPS 协议".to_owned(),
        ));
    }

    let mut out_parts = Vec::with_capacity(pairs.len());
    for (k, v) in pairs {
        if k.eq_ignore_ascii_case("GROUP-ID") {
            out_parts.push("GROUP-ID=\"subs\"".to_owned());
        } else if k.eq_ignore_ascii_case("URI") {
            out_parts.push(format!("URI=\"{}\"", resolved.as_str()));
        } else {
            out_parts.push(format!("{k}={v}"));
        }
    }
    Ok(format!("#EXT-X-MEDIA:{}", out_parts.join(",")))
}

fn hls_attr_value<'a>(attrs: &'a str, key: &str) -> Option<&'a str> {
    parse_hls_attrs(attrs)
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.trim_matches('"'))
}

fn parse_hls_attrs(attrs: &str) -> Vec<(&str, &str)> {
    let mut result = Vec::new();
    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key = attrs[key_start..i].trim();
        i += 1; // skip '='
        let val_start = i;
        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
        } else {
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
        }
        let val = attrs[val_start..i].trim();
        result.push((key, val));
    }
    result
}

fn install_sidecar_subtitles(
    video_path: &Path,
    generated: &[hs_m3u8_core::SubtitleFile],
) -> Result<Vec<PathBuf>, Error> {
    let dir = video_path
        .parent()
        .ok_or_else(|| Error::InvalidInput("已完成视频路径缺少父目录".to_owned()))?;
    let video_stem = video_path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| Error::InvalidInput("已完成视频文件名无效".to_owned()))?;

    let mut installed = Vec::with_capacity(generated.len());
    let mut used_names: HashMap<String, usize> = HashMap::new();

    for sub in generated {
        let src_name = sub
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| Error::InvalidInput("生成的字幕文件名无效".to_owned()))?;
        // stub.<lang>[.forced].srt -> 替换为 <video_stem>.<lang>[.forced].srt
        let suffix = src_name.strip_prefix("stub").unwrap_or(".und.srt");
        let base_target = format!("{video_stem}{suffix}");
        let bytes = std::fs::read(&sub.path).map_err(|cause| Error::Io {
            action: crate::IoAction::Read,
            path: sub.path.clone(),
            cause,
        })?;

        // 使用带随机后缀的 NamedTempFile + persist_noclobber，彻底避免固定临时名碰撞及 POSIX rename 静默覆盖 TOCTOU
        let mut persisted: Option<PathBuf> = None;
        let mut last_err: Option<(PathBuf, std::io::Error)> = None;
        for _attempt in 0..32 {
            let target_path = pick_free_subtitle_path(dir, &base_target, &mut used_names)?;
            let mut tmp = match tempfile::Builder::new()
                .prefix(".solen-sub-")
                .suffix(".tmp")
                .tempfile_in(dir)
            {
                Ok(f) => f,
                Err(cause) => {
                    last_err = Some((target_path, cause));
                    break;
                }
            };
            if let Err(cause) = tmp
                .as_file_mut()
                .write_all(&bytes)
                .and_then(|()| tmp.as_file().sync_all())
            {
                last_err = Some((target_path, cause));
                break;
            }
            match tmp.persist_noclobber(&target_path) {
                Ok(_) => {
                    persisted = Some(target_path);
                    break;
                }
                Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    continue;
                }
                Err(err) => {
                    last_err = Some((target_path, err.error));
                    break;
                }
            }
        }
        let Some(target_path) = persisted else {
            for done in installed {
                let _ = std::fs::remove_file(done);
            }
            if let Some((path, cause)) = last_err {
                return Err(Error::Io {
                    action: crate::IoAction::Create,
                    path,
                    cause,
                });
            }
            return Err(Error::InvalidInput(
                "无法为外挂字幕排他分配空闲文件名".to_owned(),
            ));
        };
        installed.push(target_path);
    }
    Ok(installed)
}

fn pick_free_subtitle_path(
    dir: &Path,
    base_name: &str,
    used_names: &mut HashMap<String, usize>,
) -> Result<PathBuf, Error> {
    let (stem, ext) = base_name
        .rsplit_once('.')
        .map_or((base_name, "srt"), |(s, e)| (s, e));
    for n in 1usize..=999 {
        let candidate_name = if n == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem}.{n}.{ext}")
        };
        let key = candidate_name.to_ascii_lowercase();
        if used_names.contains_key(&key) {
            continue;
        }
        let path = dir.join(&candidate_name);
        if std::fs::symlink_metadata(&path).is_err() {
            used_names.insert(key, n);
            return Ok(path);
        }
    }
    Err(Error::InvalidInput(
        "无法为外挂字幕分配空闲文件名".to_owned(),
    ))
}
