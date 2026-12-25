//! Issue #64 硬性验收集成测试：
//! 基于仓库自带真实 H.264 + AAC 媒体样本与内置静态 FFmpeg 9.1，验证：
//! 1. MKV → MP4 → MKV 无损往返：逐包 SHA-256、解码帧数、双音轨语言与默认标志、软字幕、章节、封面与时间戳 100% 一致，原文件零修改；
//! 2. 无损提取原音轨（单轨/多轨 `.m4a`/`.mka` 及原生 `.opus`/`.flac`/`.mp3`）；
//! 3. 混流外挂音轨与外挂 `.srt`/`.vtt`/`.ass` 软字幕；
//! 4. 关键帧对齐无损截取与同规格多段无损拼接（及参数不匹配拒绝）；
//! 5. 不兼容编码预检拒绝、中途取消自动清理 `.solen-tmp-*`、重名防覆盖与原文件 SHA-256 不变。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use hs_m3u8_ffmpeg_sys::{AV_NOPTS_VALUE, AVMEDIA_TYPE_AUDIO, AVMEDIA_TYPE_SUBTITLE, AVRational};
use solen_toolbox::ffi::{
    CustomStreamSpec, ExtractedCover, InputContext, MICROS_TB, MILLIS_TB, OutputContext, Packet,
    SubtitleCodecKind, build_disposition, codec_ids, subtitle_codec_id,
};
use solen_toolbox::{
    AudioExportFormat, CancelToken, ChapterInfo, ClipRange, ConcatRequest, ConflictPolicy,
    ExternalAudioInput, ExternalSubtitleInput, ExtractAudioRequest, RemuxRequest, StreamKind,
    SubtitleCompatPolicy, TargetContainer, ToolboxError, ToolboxRequest, TrackSelection,
    check_remux_compatibility, execute, probe_keyframe_before, probe_media, sha256_file,
    verify_media_digest,
};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media")
}

fn work_dir(tag: &str) -> PathBuf {
    let mut rnd = [0u8; 6];
    let _ = getrandom::fill(&mut rnd);
    let hex: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
    let dir = std::env::temp_dir().join(format!("solen-toolbox-it-{tag}-{hex}"));
    fs::create_dir_all(&dir).expect("创建测试工作目录");
    dir
}

/// 最小合法 1×1 PNG 图片字节（用于测试封面在 MKV ↔ MP4 ↔ MKV 间的完整无损保留）。
const SAMPLE_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

/// 用仓库真实 TS 分片（含合法 H.264 视频 + AAC 音频）构造一份完整的基准 MKV：
/// - 1 路 H.264 视频（default=true）
/// - 2 路 AAC 音频（轨 1：`zho` / "中文原声" / default=true；轨 2：`eng` / "English" / default=false）
/// - 1 路 SubRip 软字幕（`zho` / "简体中文"）
/// - 2 个章节（Intro、Main）
/// - 1 张 PNG 封面附件 + 全局元数据
fn build_rich_sample_mkv(dir: &Path, name: &str) -> PathBuf {
    let seg0 = fixture_dir().join("ts_a/seg0.ts");
    let cancel = CancelToken::new();

    // 先把 seg0.ts 转为干净的中间 MP4（保证 H.264 和 AAC extradata/ASC 完整，无 ADTS 残留）
    let clean_mp4 = dir.join(format!("{name}.base.mp4"));
    let base_req = RemuxRequest {
        input: seg0,
        output: Some(clean_mp4.clone()),
        container: TargetContainer::Mp4,
        tracks: Vec::new(),
        external_audios: Vec::new(),
        external_subtitles: Vec::new(),
        clip: None,
        preserve_chapters: false,
        preserve_cover: false,
        preserve_metadata: false,
        subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
        conflict: ConflictPolicy::Fail,
    };
    execute(&ToolboxRequest::Remux(base_req), &cancel, &mut |_| {}).expect("准备基础 MP4 样本");

    let mut base_in_1 = InputContext::open(&clean_mp4, cancel.clone()).expect("打开基础样本 1");
    let mut base_in_2 = InputContext::open(&clean_mp4, cancel.clone()).expect("打开基础样本 2");
    let snaps = base_in_1.streams();
    let v_snap = snaps
        .iter()
        .find(|s| s.kind == StreamKind::Video)
        .expect("基础样本含视频")
        .clone();
    let a_snap = snaps
        .iter()
        .find(|s| s.kind == StreamKind::Audio)
        .expect("基础样本含音频")
        .clone();

    let mkv_path = dir.join(format!("{name}.mkv"));
    let mut out =
        OutputContext::create(&mkv_path, "matroska", cancel.clone()).expect("创建样本 MKV");
    let mut global_meta = BTreeMap::new();
    global_meta.insert("title".to_owned(), "Solen Lossless Test".to_owned());
    out.set_metadata(&global_meta).expect("写全局元数据");

    let dur = base_in_1.duration_us().unwrap_or(2_000_000);
    let mid = dur / 2;
    out.set_chapters(&[
        ChapterInfo {
            id: 1,
            start_us: 0,
            end_us: mid,
            title: Some("Chapter 1: Intro".to_owned()),
        },
        ChapterInfo {
            id: 2,
            start_us: mid,
            end_us: dur,
            title: Some("Chapter 2: Main".to_owned()),
        },
    ])
    .expect("写章节");

    // 轨 0：视频
    let v_meta = BTreeMap::new();
    let v_out = out
        .add_copied_stream_from(
            &base_in_1,
            v_snap.index,
            v_snap.time_base,
            None,
            build_disposition(true, false),
            &v_meta,
        )
        .expect("加视频流");

    // 轨 1：中文默认音轨
    let mut a1_meta = BTreeMap::new();
    a1_meta.insert("language".to_owned(), "chi".to_owned());
    a1_meta.insert("title".to_owned(), "中文原声".to_owned());
    let a1_out = out
        .add_copied_stream_from(
            &base_in_1,
            a_snap.index,
            a_snap.time_base,
            None,
            build_disposition(true, false),
            &a1_meta,
        )
        .expect("加中文音轨");

    // 轨 2：英文非默认音轨
    let mut a2_meta = BTreeMap::new();
    a2_meta.insert("language".to_owned(), "eng".to_owned());
    a2_meta.insert("title".to_owned(), "English Track".to_owned());
    let a2_out = out
        .add_copied_stream_from(
            &base_in_2,
            a_snap.index,
            a_snap.time_base,
            None,
            build_disposition(false, false),
            &a2_meta,
        )
        .expect("加英文音轨");

    // 轨 3：SubRip 软字幕
    let mut s_meta = BTreeMap::new();
    s_meta.insert("language".to_owned(), "chi".to_owned());
    s_meta.insert("title".to_owned(), "简体中文".to_owned());
    let s_out = out
        .add_custom_stream(CustomStreamSpec {
            codec_type: AVMEDIA_TYPE_SUBTITLE,
            codec_id: subtitle_codec_id(SubtitleCodecKind::SubRip),
            time_base: MILLIS_TB,
            extradata: &[],
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
            disposition: build_disposition(true, false),
            metadata: &s_meta,
        })
        .expect("加字幕流");

    // 封面 PNG
    let cover = ExtractedCover {
        stream_index: 0,
        codec_id: codec_ids::PNG,
        mime_type: "image/png".to_owned(),
        filename: "cover.png".to_owned(),
        bytes: SAMPLE_PNG.to_vec(),
        width: Some(1),
        height: Some(1),
    };
    out.add_cover_stream(&cover, TargetContainer::Mkv)
        .expect("加封面");

    out.write_header(TargetContainer::Mkv).expect("写 MKV 头");

    let v_tb = out.stream_time_base(v_out).unwrap();
    let a1_tb = out.stream_time_base(a1_out).unwrap();
    let a2_tb = out.stream_time_base(a2_out).unwrap();
    let s_tb = out.stream_time_base(s_out).unwrap();

    // 写视频 + 第一音轨
    let mut pkt = Packet::new().unwrap();
    while base_in_1.read_packet(&mut pkt).unwrap() {
        let Some(idx) = pkt.stream_index() else {
            continue;
        };
        let (target_idx, src_tb, dst_tb) = if idx == v_snap.index {
            (v_out, v_snap.time_base, v_tb)
        } else if idx == a_snap.index {
            (a1_out, a_snap.time_base, a1_tb)
        } else {
            continue;
        };
        let p = pkt.raw_mut();
        p.stream_index = target_idx as i32;
        p.pts = solen_toolbox::ffi::rescale_ts(p.pts, src_tb, dst_tb);
        p.dts = solen_toolbox::ffi::rescale_ts(p.dts, src_tb, dst_tb);
        p.duration = solen_toolbox::ffi::rescale_duration(p.duration, src_tb, dst_tb);
        p.pos = -1;
        out.write_packet(&mut pkt).expect("写主包");
    }

    // 写第二音轨
    while base_in_2.read_packet(&mut pkt).unwrap() {
        if pkt.stream_index() != Some(a_snap.index) {
            continue;
        }
        let p = pkt.raw_mut();
        p.stream_index = a2_out as i32;
        p.pts = solen_toolbox::ffi::rescale_ts(p.pts, a_snap.time_base, a2_tb);
        p.dts = solen_toolbox::ffi::rescale_ts(p.dts, a_snap.time_base, a2_tb);
        p.duration = solen_toolbox::ffi::rescale_duration(p.duration, a_snap.time_base, a2_tb);
        p.pos = -1;
        out.write_packet(&mut pkt).expect("写第二音轨包");
    }

    // 写 2 条软字幕
    for (start_ms, dur_ms, text) in [(100i64, 500i64, "你好世界"), (800i64, 600i64, "无损测试")]
    {
        let mut sp = Packet::from_bytes(text.as_bytes()).unwrap();
        let ts = solen_toolbox::ffi::rescale_ts(start_ms, MILLIS_TB, s_tb);
        let dur = solen_toolbox::ffi::rescale_duration(dur_ms, MILLIS_TB, s_tb);
        let p = sp.raw_mut();
        p.stream_index = s_out as i32;
        p.pts = ts;
        p.dts = ts;
        p.duration = dur;
        p.pos = -1;
        out.write_packet(&mut sp).expect("写字幕包");
    }

    out.finish().expect("完成样本 MKV");
    let _ = fs::remove_file(&clean_mp4);
    mkv_path
}

#[test]
fn mkv_to_mp4_to_mkv_roundtrip_preserves_frames_audio_tracks_metadata_chapters_and_cover() {
    let dir = work_dir("roundtrip");
    let orig_mkv = build_rich_sample_mkv(&dir, "origin");
    let orig_sha = sha256_file(&orig_mkv).expect("计算原文件摘要");
    let orig_digest = verify_media_digest(&orig_mkv).expect("计算原 MKV 解码摘要");

    // 确认基准样本包含：1 视频 + 2 音轨 + 1 字幕 + 2 章节 + 1 封面，且视频/音频可真实解码出帧
    assert_eq!(orig_digest.streams.len(), 4);
    assert!(
        orig_digest.streams[0].decoded_frames > 0,
        "视频应真实解码出帧"
    );
    assert!(
        orig_digest.streams[1].decoded_frames > 0,
        "音频 1 应真实解码出帧"
    );
    assert!(
        orig_digest.streams[2].decoded_frames > 0,
        "音频 2 应真实解码出帧"
    );
    assert_eq!(orig_digest.streams[1].language.as_deref(), Some("zho"));
    assert!(orig_digest.streams[1].is_default);
    assert_eq!(orig_digest.streams[2].language.as_deref(), Some("eng"));
    assert!(!orig_digest.streams[2].is_default);
    assert_eq!(orig_digest.chapters.len(), 2);
    assert_eq!(orig_digest.cover_sha256s.len(), 1);

    let cancel = CancelToken::new();

    // 第一跳：MKV -> MP4
    let mid_mp4 = dir.join("roundtrip.mp4");
    let res1 = execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: orig_mkv.clone(),
            output: Some(mid_mp4.clone()),
            container: TargetContainer::Mp4,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: None,
            preserve_chapters: true,
            preserve_cover: true,
            preserve_metadata: true,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("MKV -> MP4 应成功");
    assert_eq!(res1.chapters_written, 2);
    assert_eq!(res1.covers_written, 1);

    let mp4_digest = verify_media_digest(&mid_mp4).expect("核验 MP4 摘要");

    // 第二跳：MP4 -> MKV
    let back_mkv = dir.join("roundtrip.back.mkv");
    let res2 = execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: mid_mp4.clone(),
            output: Some(back_mkv.clone()),
            container: TargetContainer::Mkv,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: None,
            preserve_chapters: true,
            preserve_cover: true,
            preserve_metadata: true,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("MP4 -> MKV 应成功");
    assert_eq!(res2.chapters_written, 2);
    assert_eq!(res2.covers_written, 1);

    let back_digest = verify_media_digest(&back_mkv).expect("核验回转 MKV 摘要");

    // 核心验收：原文件 SHA-256 分毫不变
    assert_eq!(
        sha256_file(&orig_mkv).expect("再次校验原文件"),
        orig_sha,
        "原输入文件 SHA-256 必须分毫不变"
    );

    // 核对视频与双路音频在 MKV -> MP4 -> MKV 全程：逐包 SHA-256、包数、解码帧数、语言、默认标志、起止时间戳 100% 一致
    let orig_av: Vec<_> = orig_digest
        .streams
        .iter()
        .filter(|s| matches!(s.kind, StreamKind::Video | StreamKind::Audio))
        .collect();
    let mp4_av: Vec<_> = mp4_digest
        .streams
        .iter()
        .filter(|s| matches!(s.kind, StreamKind::Video | StreamKind::Audio))
        .collect();
    let back_av: Vec<_> = back_digest
        .streams
        .iter()
        .filter(|s| matches!(s.kind, StreamKind::Video | StreamKind::Audio))
        .collect();

    assert_eq!(orig_av.len(), 3);
    assert_eq!(mp4_av.len(), 3);
    assert_eq!(back_av.len(), 3);

    for i in 0..3 {
        assert_eq!(orig_av[i].kind, mp4_av[i].kind, "MP4 流 #{i} 类型一致");
        assert_eq!(orig_av[i].kind, back_av[i].kind, "MKV 流 #{i} 类型一致");
        assert_eq!(
            orig_av[i].packet_count, mp4_av[i].packet_count,
            "MP4 流 #{i} 包数一致"
        );
        assert_eq!(
            orig_av[i].packet_count, back_av[i].packet_count,
            "回转 MKV 流 #{i} 包数一致"
        );
        assert_eq!(
            orig_av[i].packet_sha256, mp4_av[i].packet_sha256,
            "MP4 流 #{i} 逐包 SHA-256 必须 100% 一致"
        );
        assert_eq!(
            orig_av[i].packet_sha256, back_av[i].packet_sha256,
            "回转 MKV 流 #{i} 逐包 SHA-256 必须 100% 一致"
        );
        assert_eq!(
            orig_av[i].decoded_frames, mp4_av[i].decoded_frames,
            "MP4 流 #{i} 解码帧数一致"
        );
        assert_eq!(
            orig_av[i].decoded_frames, back_av[i].decoded_frames,
            "回转 MKV 流 #{i} 解码帧数一致"
        );
        assert_eq!(
            orig_av[i].language, mp4_av[i].language,
            "MP4 流 #{i} 语言一致"
        );
        assert_eq!(
            orig_av[i].language, back_av[i].language,
            "回转 MKV 流 #{i} 语言一致"
        );
        assert_eq!(
            orig_av[i].is_default, back_av[i].is_default,
            "回转 MKV 流 #{i} 默认轨标志一致"
        );
        // 时间戳误差不超过 Matroska 1ms 时间基舍入（<= 2000 us）
        if let (Some(a), Some(b)) = (orig_av[i].first_pts_us, back_av[i].first_pts_us) {
            assert!((a - b).abs() <= 2000, "流 #{i} 起点时间戳漂移：{a} vs {b}");
        }
        if let (Some(a), Some(b)) = (orig_av[i].last_pts_us, back_av[i].last_pts_us) {
            assert!((a - b).abs() <= 2000, "流 #{i} 终点时间戳漂移：{a} vs {b}");
        }
    }

    // 核对章节标题与数量 100% 保留
    assert_eq!(mp4_digest.chapters.len(), 2);
    assert_eq!(back_digest.chapters.len(), 2);
    assert_eq!(
        back_digest.chapters[0].title.as_deref(),
        Some("Chapter 1: Intro")
    );
    assert_eq!(
        back_digest.chapters[1].title.as_deref(),
        Some("Chapter 2: Main")
    );

    // 核对封面图片 SHA-256 往返 100% 一致
    assert_eq!(orig_digest.cover_sha256s, mp4_digest.cover_sha256s);
    assert_eq!(orig_digest.cover_sha256s, back_digest.cover_sha256s);

    // 核对字幕流往返文本包仍存在
    let back_sub = back_digest
        .streams
        .iter()
        .find(|s| s.kind == StreamKind::Subtitle)
        .expect("回转 MKV 应保留字幕轨");
    assert_eq!(back_sub.packet_count, 2);
    assert_eq!(back_sub.language.as_deref(), Some("zho"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn extract_audio_tracks_losslessly_and_preserve_source() {
    let dir = work_dir("extract-audio");
    let src_mkv = build_rich_sample_mkv(&dir, "audio_src");
    let src_sha = sha256_file(&src_mkv).unwrap();
    let src_digest = verify_media_digest(&src_mkv).unwrap();
    let probe = probe_media(&src_mkv).unwrap();
    let audio_indices: Vec<usize> = probe
        .tracks
        .iter()
        .filter(|t| t.kind == StreamKind::Audio)
        .map(|t| t.index)
        .collect();
    assert_eq!(audio_indices.len(), 2);

    let cancel = CancelToken::new();
    let out = execute(
        &ToolboxRequest::ExtractAudio(ExtractAudioRequest {
            input: src_mkv.clone(),
            output_dir: Some(dir.clone()),
            output_file: None,
            audio_streams: audio_indices.clone(),
            format: AudioExportFormat::Auto,
            conflict: ConflictPolicy::AutoNumber,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("双音轨提取应成功");

    assert_eq!(out.outputs.len(), 2);
    assert!(out.outputs[0].extension().and_then(|e| e.to_str()) == Some("m4a"));
    assert!(out.outputs[1].extension().and_then(|e| e.to_str()) == Some("m4a"));

    let d0 = verify_media_digest(&out.outputs[0]).unwrap();
    let d1 = verify_media_digest(&out.outputs[1]).unwrap();
    assert_eq!(d0.streams.len(), 1);
    assert_eq!(d1.streams.len(), 1);
    assert_eq!(
        d0.streams[0].packet_sha256,
        src_digest.streams[1].packet_sha256
    );
    assert_eq!(
        d1.streams[0].packet_sha256,
        src_digest.streams[2].packet_sha256
    );
    assert_eq!(sha256_file(&src_mkv).unwrap(), src_sha);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mux_external_srt_and_ass_subtitles_and_external_audio() {
    let dir = work_dir("mux-external");
    let seg0 = fixture_dir().join("ts_a/seg0.ts");
    let srt_path = dir.join("extra.srt");
    fs::write(
        &srt_path,
        "1\n00:00:00,200 --> 00:00:01,200\n外挂中文字幕\n\n2\n00:00:01,300 --> 00:00:01,900\n第二句\n",
    )
    .unwrap();
    let ass_path = dir.join("styled.ass");
    fs::write(
        &ass_path,
        "[Script Info]\nTitle: Styled\n\n[V4+ Styles]\nFormat: Name, Fontname\nStyle: Default,Arial\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.10,0:00:01.00,Default,,0,0,0,,{\\an8}特效字幕\n",
    )
    .unwrap();

    let cancel = CancelToken::new();
    // 1. 混流外挂 SRT + ASS + 外挂音轨到 MKV
    let out_mkv = dir.join("muxed.mkv");
    let res_mkv = execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: seg0.clone(),
            output: Some(out_mkv.clone()),
            container: TargetContainer::Mkv,
            tracks: Vec::new(),
            external_audios: vec![ExternalAudioInput {
                path: seg0.clone(),
                stream_index: None,
                language: Some("jpn".to_owned()),
                title: Some("日本語".to_owned()),
                default: false,
            }],
            external_subtitles: vec![
                ExternalSubtitleInput {
                    path: srt_path.clone(),
                    language: Some("zh-Hans".to_owned()),
                    title: Some("简体中字".to_owned()),
                    default: true,
                    forced: false,
                },
                ExternalSubtitleInput {
                    path: ass_path.clone(),
                    language: Some("eng".to_owned()),
                    title: Some("Styled ASS".to_owned()),
                    default: false,
                    forced: false,
                },
            ],
            clip: None,
            preserve_chapters: true,
            preserve_cover: true,
            preserve_metadata: true,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("混流至 MKV 应成功");
    assert_eq!(res_mkv.verified_streams, 5); // 1V + 2A + 2S
    let p_mkv = probe_media(&out_mkv).unwrap();
    let subs: Vec<_> = p_mkv
        .tracks
        .iter()
        .filter(|t| t.kind == StreamKind::Subtitle)
        .collect();
    assert_eq!(subs.len(), 2);
    assert_eq!(subs[0].codec, "subrip");
    assert_eq!(subs[0].language.as_deref(), Some("zho"));
    assert!(subs[0].is_default);
    assert_eq!(subs[1].codec, "ass");
    assert_eq!(subs[1].language.as_deref(), Some("eng"));

    // 2. ASS 混流到 MP4：StrictReject 必须提前拒绝；ConvertToMovText 应给警告并成功转为 mov_text
    let strict_req = RemuxRequest {
        input: seg0.clone(),
        output: Some(dir.join("strict_fail.mp4")),
        container: TargetContainer::Mp4,
        tracks: Vec::new(),
        external_audios: Vec::new(),
        external_subtitles: vec![ExternalSubtitleInput {
            path: ass_path.clone(),
            language: Some("zho".to_owned()),
            title: None,
            default: true,
            forced: false,
        }],
        clip: None,
        preserve_chapters: true,
        preserve_cover: true,
        preserve_metadata: true,
        subtitle_policy: SubtitleCompatPolicy::StrictReject,
        conflict: ConflictPolicy::Fail,
    };
    let probe_src = probe_media(&seg0).unwrap();
    let compat = check_remux_compatibility(&probe_src, &strict_req).unwrap();
    assert!(!compat.compatible);
    assert_eq!(compat.recommended_container, Some(TargetContainer::Mkv));
    assert!(matches!(
        execute(&ToolboxRequest::Remux(strict_req), &cancel, &mut |_| {}),
        Err(ToolboxError::Incompatible(_))
    ));

    let out_mp4 = dir.join("muxed.mp4");
    let res_mp4 = execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: seg0,
            output: Some(out_mp4.clone()),
            container: TargetContainer::Mp4,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: vec![ExternalSubtitleInput {
                path: ass_path,
                language: Some("zho".to_owned()),
                title: Some("中字".to_owned()),
                default: true,
                forced: false,
            }],
            clip: None,
            preserve_chapters: true,
            preserve_cover: true,
            preserve_metadata: true,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("ConvertToMovText 混流到 MP4 应成功");
    assert!(!res_mp4.warnings.is_empty());
    let p_mp4 = probe_media(&out_mp4).unwrap();
    assert!(
        p_mp4
            .tracks
            .iter()
            .any(|t| t.kind == StreamKind::Subtitle && t.codec == "mov_text")
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn concat_two_segments_and_keyframe_clip_and_cancel_cleanup() {
    let dir = work_dir("concat-clip");
    let seg0 = fixture_dir().join("ts_a/seg0.ts");
    let seg1 = fixture_dir().join("ts_a/seg1.ts");
    let cancel = CancelToken::new();

    // 先各自转为 MP4 片段（同编码、同分辨率、同采样率）
    let p0 = dir.join("part1.mp4");
    let p1 = dir.join("part2.mp4");
    for (src, dst) in [(&seg0, &p0), (&seg1, &p1)] {
        execute(
            &ToolboxRequest::Remux(RemuxRequest {
                input: src.clone(),
                output: Some(dst.clone()),
                container: TargetContainer::Mp4,
                tracks: Vec::new(),
                external_audios: Vec::new(),
                external_subtitles: Vec::new(),
                clip: None,
                preserve_chapters: false,
                preserve_cover: false,
                preserve_metadata: false,
                subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
                conflict: ConflictPolicy::Fail,
            }),
            &cancel,
            &mut |_| {},
        )
        .expect("生成拼接分段");
    }

    let d0 = verify_media_digest(&p0).unwrap();
    let d1 = verify_media_digest(&p1).unwrap();

    // 同规格双段无损拼接（自动生成 2 个分段章节）
    let joined = dir.join("joined.mkv");
    let concat_res = execute(
        &ToolboxRequest::Concat(ConcatRequest {
            inputs: vec![p0.clone(), p1.clone()],
            output: Some(joined.clone()),
            container: TargetContainer::Mkv,
            generate_chapters: true,
            preserve_cover: true,
            preserve_metadata: true,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("同规格双段无损拼接应成功");
    assert_eq!(concat_res.chapters_written, 2);

    let joined_digest = verify_media_digest(&joined).unwrap();
    assert_eq!(
        joined_digest.streams[0].packet_count,
        d0.streams[0].packet_count + d1.streams[0].packet_count,
        "拼接后视频包总数应等于两段之和"
    );
    assert_eq!(
        joined_digest.streams[1].packet_count,
        d0.streams[1].packet_count + d1.streams[1].packet_count,
        "拼接后音频包总数应等于两段之和"
    );

    // 关键帧对齐探测与无损截取
    let total_dur = probe_media(&joined)
        .unwrap()
        .duration_us
        .unwrap_or(4_000_000);
    let mid_us = total_dur / 2;
    let align = probe_keyframe_before(&joined, mid_us, &cancel).expect("探测关键帧");
    assert!(align.has_video);
    assert!(align.aligned_us <= mid_us);

    let clipped = dir.join("clipped.mp4");
    let clip_res = execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: joined.clone(),
            output: Some(clipped.clone()),
            container: TargetContainer::Mp4,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: Some(ClipRange {
                start_us: mid_us,
                end_us: Some(total_dur),
            }),
            preserve_chapters: true,
            preserve_cover: false,
            preserve_metadata: true,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("关键帧无损截取应成功");
    assert_eq!(clip_res.aligned_start_us, Some(align.aligned_us));
    let clip_digest = verify_media_digest(&clipped).unwrap();
    assert!(clip_digest.streams[0].decoded_frames > 0);
    assert!(clip_digest.streams[0].packet_count < joined_digest.streams[0].packet_count);

    // 验证取消时立即中止并清理所有 .solen-tmp-* 临时文件
    let pre_cancelled = CancelToken::new();
    pre_cancelled.cancel();
    let cancel_out = dir.join("should_not_exist.mp4");
    let err = execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: joined.clone(),
            output: Some(cancel_out.clone()),
            container: TargetContainer::Mp4,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: None,
            preserve_chapters: false,
            preserve_cover: false,
            preserve_metadata: false,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::Fail,
        }),
        &pre_cancelled,
        &mut |_| {},
    );
    assert!(matches!(err, Err(ToolboxError::Cancelled)));
    assert!(!cancel_out.exists());
    for entry in fs::read_dir(&dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".solen-tmp-"),
            "取消后不应残留临时文件：{name}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn incompatible_vorbis_audio_in_mp4_is_rejected_before_writing() {
    let dir = work_dir("incompat");
    let cancel = CancelToken::new();

    // 构造一个包含 Vorbis 音轨的合法 MKV，测试转 MP4 时必须被预检拒绝
    let vorbis_mkv = dir.join("vorbis.mkv");
    let mut out = OutputContext::create(&vorbis_mkv, "matroska", cancel.clone()).unwrap();
    let empty_meta = BTreeMap::new();
    // 构造最小合法 Vorbis xiph-lacing extradata（ident + comment + setup 3 头占位即可被 matroskaenc 封装）
    let mut dummy_vorbis_extra = Vec::new();
    dummy_vorbis_extra.push(2); // 3 headers
    dummy_vorbis_extra.push(30); // header 1 size
    dummy_vorbis_extra.push(7); // header 2 size
    let mut h1 = vec![0u8; 30];
    h1[0] = 1;
    h1[1..7].copy_from_slice(b"vorbis");
    h1[11] = 2; // 2 channels
    h1[12..16].copy_from_slice(&48000u32.to_le_bytes());
    let mut h2 = vec![0u8; 7];
    h2[0] = 3;
    h2[1..7].copy_from_slice(b"vorbis");
    let mut h3 = vec![0u8; 8];
    h3[0] = 5;
    h3[1..7].copy_from_slice(b"vorbis");
    dummy_vorbis_extra.extend_from_slice(&h1);
    dummy_vorbis_extra.extend_from_slice(&h2);
    dummy_vorbis_extra.extend_from_slice(&h3);

    let a_idx = out
        .add_custom_stream(CustomStreamSpec {
            codec_type: AVMEDIA_TYPE_AUDIO,
            codec_id: codec_ids::VORBIS,
            time_base: AVRational { num: 1, den: 48000 },
            extradata: &dummy_vorbis_extra,
            width: None,
            height: None,
            sample_rate: Some(48000),
            channels: Some(2),
            disposition: build_disposition(true, false),
            metadata: &empty_meta,
        })
        .unwrap();
    out.write_header(TargetContainer::Mkv).unwrap();
    let mut pkt = Packet::from_bytes(&[0u8; 16]).unwrap();
    let p = pkt.raw_mut();
    p.stream_index = a_idx as i32;
    p.pts = 0;
    p.dts = 0;
    p.duration = 1024;
    out.write_packet(&mut pkt).unwrap();
    out.finish().unwrap();

    let bad_mp4 = dir.join("reject.mp4");
    let req = RemuxRequest {
        input: vorbis_mkv.clone(),
        output: Some(bad_mp4.clone()),
        container: TargetContainer::Mp4,
        tracks: vec![TrackSelection {
            stream_index: 0,
            language: None,
            title: None,
            default: None,
            forced: None,
        }],
        external_audios: Vec::new(),
        external_subtitles: Vec::new(),
        clip: None,
        preserve_chapters: false,
        preserve_cover: false,
        preserve_metadata: false,
        subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
        conflict: ConflictPolicy::Fail,
    };
    let probe = probe_media(&vorbis_mkv).unwrap();
    let compat = check_remux_compatibility(&probe, &req).unwrap();
    assert!(!compat.compatible);
    assert_eq!(compat.recommended_container, Some(TargetContainer::Mkv));
    assert!(matches!(
        execute(&ToolboxRequest::Remux(req), &cancel, &mut |_| {}),
        Err(ToolboxError::Incompatible(_))
    ));
    assert!(!bad_mp4.exists(), "预检拒绝后不得写出任何目标文件");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn native_audio_exports_and_mov_remux_and_conflict_policies_work() {
    let dir = work_dir("native-audio-mov");
    let cancel = CancelToken::new();

    // 1. 构造含 Opus + FLAC + MP3 三条音轨的 MKV，验证自动原生容器导出（.opus / .flac / .mp3）
    let multi_audio_mkv = dir.join("multi_audio.mkv");
    let mut out = OutputContext::create(&multi_audio_mkv, "matroska", cancel.clone()).unwrap();
    let empty_meta = BTreeMap::new();

    // 合法 19 字节 OpusHead
    let mut opus_head = Vec::new();
    opus_head.extend_from_slice(b"OpusHead");
    opus_head.push(1);
    opus_head.push(2);
    opus_head.extend_from_slice(&312u16.to_le_bytes());
    opus_head.extend_from_slice(&48000u32.to_le_bytes());
    opus_head.extend_from_slice(&0i16.to_le_bytes());
    opus_head.push(0);
    let opus_idx = out
        .add_custom_stream(CustomStreamSpec {
            codec_type: AVMEDIA_TYPE_AUDIO,
            codec_id: codec_ids::OPUS,
            time_base: AVRational { num: 1, den: 48000 },
            extradata: &opus_head,
            width: None,
            height: None,
            sample_rate: Some(48000),
            channels: Some(2),
            disposition: build_disposition(true, false),
            metadata: &empty_meta,
        })
        .unwrap();

    // 合法 34 字节 FLAC STREAMINFO
    let mut flac_info = [0u8; 34];
    flac_info[0..2].copy_from_slice(&4096u16.to_be_bytes());
    flac_info[2..4].copy_from_slice(&4096u16.to_be_bytes());
    // 44100 Hz, 2 ch, 16-bit
    flac_info[10] = 0x0A;
    flac_info[11] = 0xC4;
    flac_info[12] = 0x42;
    flac_info[13] = 0xF0;
    let flac_idx = out
        .add_custom_stream(CustomStreamSpec {
            codec_type: AVMEDIA_TYPE_AUDIO,
            codec_id: codec_ids::FLAC,
            time_base: AVRational { num: 1, den: 44100 },
            extradata: &flac_info,
            width: None,
            height: None,
            sample_rate: Some(44100),
            channels: Some(2),
            disposition: build_disposition(false, false),
            metadata: &empty_meta,
        })
        .unwrap();

    let mp3_idx = out
        .add_custom_stream(CustomStreamSpec {
            codec_type: AVMEDIA_TYPE_AUDIO,
            codec_id: codec_ids::MP3,
            time_base: AVRational { num: 1, den: 44100 },
            extradata: &[],
            width: None,
            height: None,
            sample_rate: Some(44100),
            channels: Some(2),
            disposition: build_disposition(false, false),
            metadata: &empty_meta,
        })
        .unwrap();

    out.write_header(TargetContainer::Mkv).unwrap();
    for (sidx, payload) in [
        (opus_idx, vec![0xFCu8, 0xFF, 0xFE, 0x01]),
        (flac_idx, vec![0xFFu8, 0xF8, 0x69, 0x02, 0x00]),
        (mp3_idx, vec![0xFFu8, 0xFB, 0x90, 0x64, 0x00, 0x00]),
    ] {
        let mut pkt = Packet::from_bytes(&payload).unwrap();
        let p = pkt.raw_mut();
        p.stream_index = sidx as i32;
        p.pts = 0;
        p.dts = 0;
        p.duration = 960;
        out.write_packet(&mut pkt).unwrap();
    }
    out.finish().unwrap();

    let ext_out = execute(
        &ToolboxRequest::ExtractAudio(ExtractAudioRequest {
            input: multi_audio_mkv.clone(),
            output_dir: Some(dir.clone()),
            output_file: None,
            audio_streams: vec![0, 1, 2],
            format: AudioExportFormat::Auto,
            conflict: ConflictPolicy::AutoNumber,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("多编码原生音频导出应成功");
    assert_eq!(ext_out.outputs.len(), 3);
    assert_eq!(
        ext_out.outputs[0].extension().and_then(|e| e.to_str()),
        Some("opus")
    );
    assert_eq!(
        ext_out.outputs[1].extension().and_then(|e| e.to_str()),
        Some("flac")
    );
    assert_eq!(
        ext_out.outputs[2].extension().and_then(|e| e.to_str()),
        Some("mp3")
    );
    assert!(fs::read(&ext_out.outputs[0]).unwrap().starts_with(b"OggS"));
    assert!(fs::read(&ext_out.outputs[1]).unwrap().starts_with(b"fLaC"));

    // 2. 验证 MOV 转封装与重名 AutoNumber / Fail 保护
    let seg0 = fixture_dir().join("ts_a/seg0.ts");
    let mov_out = dir.join("clip.mov");
    let first_mov = execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: seg0.clone(),
            output: Some(mov_out.clone()),
            container: TargetContainer::Mov,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: None,
            preserve_chapters: true,
            preserve_cover: true,
            preserve_metadata: true,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("MOV 无损转封装应成功");
    assert_eq!(first_mov.outputs[0], mov_out);

    // 再次输出到同一路径：Fail 必须拒绝，AutoNumber 必须自动编号且不改动原 mov
    let mov_sha = sha256_file(&mov_out).unwrap();
    let fail_err = execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: seg0.clone(),
            output: Some(mov_out.clone()),
            container: TargetContainer::Mov,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: None,
            preserve_chapters: true,
            preserve_cover: true,
            preserve_metadata: true,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    );
    assert!(matches!(fail_err, Err(ToolboxError::OutputExists { .. })));

    let auto_mov = execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: seg0,
            output: Some(mov_out.clone()),
            container: TargetContainer::Mov,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: None,
            preserve_chapters: true,
            preserve_cover: true,
            preserve_metadata: true,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::AutoNumber,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("AutoNumber 应自动编号另存");
    assert_eq!(auto_mov.outputs[0], dir.join("clip (2).mov"));
    assert_eq!(sha256_file(&mov_out).unwrap(), mov_sha);

    // 3. 验证拼接流数不一致时返回 ConcatMismatch
    let mismatch = execute(
        &ToolboxRequest::Concat(ConcatRequest {
            inputs: vec![mov_out, multi_audio_mkv],
            output: Some(dir.join("bad_concat.mkv")),
            container: TargetContainer::Mkv,
            generate_chapters: false,
            preserve_cover: false,
            preserve_metadata: false,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    );
    assert!(matches!(
        mismatch,
        Err(ToolboxError::ConcatMismatch {
            segment_index: 2,
            ..
        })
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn review_fixes_guard_duplicates_autonumber_keyframe_and_ogg_eos() {
    let dir = work_dir("review-regressions");
    let cancel = CancelToken::new();
    let seg0 = fixture_dir().join("ts_a/seg0.ts");

    // 1. 重复 stream_index 必须直接拒绝
    let dup_err = execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: seg0.clone(),
            output: Some(dir.join("dup.mp4")),
            container: TargetContainer::Mp4,
            tracks: vec![
                TrackSelection {
                    stream_index: 0,
                    language: None,
                    title: None,
                    default: None,
                    forced: None,
                },
                TrackSelection {
                    stream_index: 0,
                    language: None,
                    title: None,
                    default: None,
                    forced: None,
                },
            ],
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: None,
            preserve_chapters: false,
            preserve_cover: false,
            preserve_metadata: false,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    );
    assert!(matches!(dup_err, Err(ToolboxError::InvalidInput(_))));

    // 2. 显式输出到输入文件本身必须拒绝；AutoNumber 顺延若撞到另一输入文件，应跳过继续顺延且原文件零改动
    let src_mp4 = dir.join("sample.mp4");
    execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: seg0,
            output: Some(src_mp4.clone()),
            container: TargetContainer::Mp4,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: None,
            preserve_chapters: false,
            preserve_cover: false,
            preserve_metadata: false,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("准备样本 MP4");
    let src_sha = sha256_file(&src_mp4).unwrap();
    let direct_err = execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: src_mp4.clone(),
            output: Some(src_mp4.clone()),
            container: TargetContainer::Mp4,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: None,
            preserve_chapters: false,
            preserve_cover: false,
            preserve_metadata: false,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::AutoNumber,
        }),
        &cancel,
        &mut |_| {},
    );
    assert!(matches!(
        direct_err,
        Err(ToolboxError::OutputIsInput { .. })
    ));

    let occupied = dir.join("export.mp4");
    fs::write(&occupied, b"existing-unrelated").unwrap();
    let second_input = dir.join("export (2).mp4");
    fs::copy(&src_mp4, &second_input).unwrap();
    let second_sha = sha256_file(&second_input).unwrap();

    let auto_out = execute(
        &ToolboxRequest::Concat(ConcatRequest {
            inputs: vec![src_mp4.clone(), second_input.clone()],
            output: Some(occupied),
            container: TargetContainer::Mp4,
            generate_chapters: false,
            preserve_cover: false,
            preserve_metadata: false,
            conflict: ConflictPolicy::AutoNumber,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("AutoNumber 顺延撞到第二输入文件时应跳过并选 (3)");
    assert_eq!(auto_out.outputs[0], dir.join("export (3).mp4"));
    assert_eq!(sha256_file(&src_mp4).unwrap(), src_sha);
    assert_eq!(sha256_file(&second_input).unwrap(), second_sha);

    // 3. 关键帧截取后的输出视频流首个数据包必为关键帧
    let clipped = dir.join("kf_first.mp4");
    execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: src_mp4.clone(),
            output: Some(clipped.clone()),
            container: TargetContainer::Mp4,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: Some(ClipRange {
                start_us: 0,
                end_us: Some(1_000_000),
            }),
            preserve_chapters: false,
            preserve_cover: false,
            preserve_metadata: false,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("关键帧截取应成功");
    let mut reader = InputContext::open(&clipped, cancel.clone()).unwrap();
    let video_idx = reader
        .streams()
        .into_iter()
        .find(|s| s.kind == StreamKind::Video)
        .map(|s| s.index)
        .expect("截取产物应包含视频流");
    let mut first_video_key = None;
    let mut pkt = Packet::new().unwrap();
    while reader.read_packet(&mut pkt).unwrap() {
        if pkt.stream_index() == Some(video_idx) {
            first_video_key = Some(pkt.is_keyframe());
            break;
        }
    }
    assert_eq!(first_video_key, Some(true), "截取后首个视频包必须为关键帧");

    // 4. Ogg/Opus 多包导出仅首尾页设 BOS/EOS，无伪空 0 字节尾页
    let opus_mkv = dir.join("multi_pkt_opus.mkv");
    let mut out = OutputContext::create(&opus_mkv, "matroska", cancel.clone()).unwrap();
    let empty_meta = BTreeMap::new();
    let mut opus_head = Vec::new();
    opus_head.extend_from_slice(b"OpusHead");
    opus_head.push(1);
    opus_head.push(2);
    opus_head.extend_from_slice(&312u16.to_le_bytes());
    opus_head.extend_from_slice(&48000u32.to_le_bytes());
    opus_head.extend_from_slice(&0i16.to_le_bytes());
    opus_head.push(0);
    let opus_idx = out
        .add_custom_stream(CustomStreamSpec {
            codec_type: AVMEDIA_TYPE_AUDIO,
            codec_id: codec_ids::OPUS,
            time_base: AVRational { num: 1, den: 48000 },
            extradata: &opus_head,
            width: None,
            height: None,
            sample_rate: Some(48000),
            channels: Some(2),
            disposition: build_disposition(true, false),
            metadata: &empty_meta,
        })
        .unwrap();
    out.write_header(TargetContainer::Mkv).unwrap();
    for i in 0..3i64 {
        let mut op = Packet::from_bytes(&[0xFC, 0xFF, 0xFE, (i + 1) as u8]).unwrap();
        let raw = op.raw_mut();
        raw.stream_index = opus_idx as i32;
        raw.pts = i * 960;
        raw.dts = i * 960;
        raw.duration = 960;
        out.write_packet(&mut op).unwrap();
    }
    out.finish().unwrap();

    let opus_out = execute(
        &ToolboxRequest::ExtractAudio(ExtractAudioRequest {
            input: opus_mkv,
            output_dir: Some(dir.clone()),
            output_file: None,
            audio_streams: vec![0],
            format: AudioExportFormat::Opus,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("多包 Opus 导出应成功");
    let ogg = fs::read(&opus_out.outputs[0]).unwrap();
    let mut pos = 0usize;
    let mut pages = Vec::new();
    while pos + 27 <= ogg.len() {
        assert_eq!(&ogg[pos..pos + 4], b"OggS");
        let header_type = ogg[pos + 5];
        let segs = ogg[pos + 26] as usize;
        let lacing = &ogg[pos + 27..pos + 27 + segs];
        let body_len: usize = lacing.iter().map(|&b| b as usize).sum();
        pages.push((header_type, body_len));
        pos += 27 + segs + body_len;
    }
    assert_eq!(pos, ogg.len());
    // OpusHead + OpusTags + 3 audio packets = 5 pages
    assert_eq!(pages.len(), 5);
    assert_eq!(pages[0].0, 0x02, "首页必须为 BOS");
    assert_eq!(pages[4].0, 0x04, "末页必须为 EOS");
    assert!(pages[4].1 > 0, "末页必须携带真实尾包而非空负载");
    for &(ht, _) in &pages[1..4] {
        assert_eq!(ht, 0x00, "中间页不应带 BOS/EOS 标志");
    }

    // 5. 非零起点主输入（10000s 起步）混流外挂字幕时自动归零对齐，且极大 clip.end_us 不溢出
    let nonzero_mkv = dir.join("nonzero_ts.mkv");
    {
        let mut src_in = InputContext::open(&src_mp4, cancel.clone()).unwrap();
        let mut nz_out = OutputContext::create(&nonzero_mkv, "matroska", cancel.clone()).unwrap();
        let mut idx_map = BTreeMap::new();
        for s in src_in.streams() {
            let oi = nz_out
                .add_copied_stream_from(
                    &src_in,
                    s.index,
                    s.time_base,
                    None,
                    s.disposition,
                    &empty_meta,
                )
                .unwrap();
            idx_map.insert(s.index, (oi, s.time_base));
        }
        nz_out.write_header(TargetContainer::Mkv).unwrap();
        let mut p = Packet::new().unwrap();
        while src_in.read_packet(&mut p).unwrap() {
            let Some(si) = p.stream_index() else { continue };
            let Some(&(oi, src_tb)) = idx_map.get(&si) else {
                continue;
            };
            let out_tb = nz_out.stream_time_base(oi).unwrap_or(src_tb);
            let offset = solen_toolbox::ffi::rescale_ts(10_000_000_000, MICROS_TB, src_tb);
            let raw = p.raw_mut();
            raw.stream_index = oi as i32;
            if raw.pts != AV_NOPTS_VALUE {
                raw.pts = solen_toolbox::ffi::rescale_ts(raw.pts + offset, src_tb, out_tb);
            }
            if raw.dts != AV_NOPTS_VALUE {
                raw.dts = solen_toolbox::ffi::rescale_ts(raw.dts + offset, src_tb, out_tb);
            }
            if raw.duration > 0 {
                raw.duration = solen_toolbox::ffi::rescale_ts(raw.duration, src_tb, out_tb);
            }
            raw.pos = -1;
            nz_out.write_packet(&mut p).unwrap();
        }
        nz_out.finish().unwrap();
    }
    let ext_srt = dir.join("align.srt");
    fs::write(
        &ext_srt,
        "1\n00:00:00,100 --> 00:00:01,000\nAligned subtitle\n",
    )
    .unwrap();
    let muxed_nz = dir.join("nonzero_muxed.mkv");
    execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: nonzero_mkv.clone(),
            output: Some(muxed_nz.clone()),
            container: TargetContainer::Mkv,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: vec![ExternalSubtitleInput {
                path: ext_srt,
                language: Some("eng".to_owned()),
                title: Some("Aligned".to_owned()),
                default: true,
                forced: false,
            }],
            clip: None,
            preserve_chapters: false,
            preserve_cover: false,
            preserve_metadata: false,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("非零起点主输入混流外挂字幕应成功");
    let mut check_nz = InputContext::open(&muxed_nz, cancel.clone()).unwrap();
    let v_idx = check_nz
        .streams()
        .into_iter()
        .find(|s| s.kind == StreamKind::Video)
        .unwrap();
    let mut first_v_us = None;
    let mut p = Packet::new().unwrap();
    while check_nz.read_packet(&mut p).unwrap() {
        if p.stream_index() == Some(v_idx.index) {
            let ts = if p.raw_ref().pts != AV_NOPTS_VALUE {
                p.raw_ref().pts
            } else {
                p.raw_ref().dts
            };
            first_v_us = Some(solen_toolbox::ffi::rescale_ts(
                ts,
                v_idx.time_base,
                MICROS_TB,
            ));
            break;
        }
    }
    assert!(
        first_v_us.is_some_and(|t| t < 5_000_000),
        "混流外挂字幕后非零起点主视频应归零对齐而非偏移 10000s：{first_v_us:?}"
    );

    let max_clip_out = dir.join("max_end_clip.mp4");
    execute(
        &ToolboxRequest::Remux(RemuxRequest {
            input: nonzero_mkv,
            output: Some(max_clip_out.clone()),
            container: TargetContainer::Mp4,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: Some(ClipRange {
                start_us: 0,
                end_us: Some(i64::MAX),
            }),
            preserve_chapters: false,
            preserve_cover: false,
            preserve_metadata: false,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::Fail,
        }),
        &cancel,
        &mut |_| {},
    )
    .expect("极大 end_us 与非零起点相加不应溢出");
    assert!(probe_media(&max_clip_out).unwrap().tracks.len() >= 2);

    let _ = fs::remove_dir_all(&dir);
}
