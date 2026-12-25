//! `solen-app` 离线无损工具箱服务层端到端集成测试：
//! 验证离线探测、关键帧扫描与取消、兼容性预检、后台无损转封装/提取音轨、事件推送与关闭拒绝契约。

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Duration;

use solen_app::toolbox::{
    AudioExportFormat, CancelToken, ConflictPolicy, ExtractAudioRequest, RemuxRequest,
    SubtitleCompatPolicy, TargetContainer, ToolboxError, ToolboxRequest,
};
use solen_app::{
    Error, Event, Service, Store, ToolboxJobId, ToolboxJobKind, ToolboxJobStatus, TorrentNetwork,
};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

fn test_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("app-toolbox")
        .join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture_ts() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/media/ts_a/seg0.ts")
        .canonicalize()
        .expect("测试媒体样本存在")
}

fn open_service(store_path: &Path) -> (Service, mpsc::UnboundedReceiver<Event>) {
    Service::new(
        Store::open(store_path).unwrap(),
        NonZeroUsize::new(2).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        solen_app::PluginConfig::without_plugins(std::env::temp_dir().join("solen-no-plugins")),
    )
    .unwrap()
}

async fn wait_toolbox_terminal(
    events: &mut mpsc::UnboundedReceiver<Event>,
    id: ToolboxJobId,
) -> solen_app::ToolboxJob {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("等待离线工具箱作业完成超时")
            .expect("事件通道提前关闭");
        if let Event::ToolboxChanged(job) = ev
            && job.id == id
            && job.is_terminal()
        {
            return *job;
        }
    }
}

#[test]
fn service_toolbox_probe_remux_extract_and_close_lifecycle() {
    let dir = test_dir("lifecycle");
    let src = fixture_ts();
    let rt = Runtime::new().unwrap();
    let (service, mut events) = open_service(&dir.join("tasks.sqlite"));
    let handle = (*service).clone();

    // 1. 相对路径在探测、关键帧扫描与启动阶段均被立即拒绝
    rt.block_on(async {
        let rel = PathBuf::from("relative/sample.ts");
        assert!(matches!(
            handle.toolbox_probe(rel.clone()).await.unwrap(),
            Err(ToolboxError::InvalidPath { .. })
        ));
        assert!(matches!(
            handle
                .toolbox_probe_keyframe(rel.clone(), 0, CancelToken::new())
                .await
                .unwrap(),
            Err(ToolboxError::InvalidPath { .. })
        ));
        let bad_req = ToolboxRequest::Remux(RemuxRequest {
            input: rel,
            output: None,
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
        });
        assert!(matches!(
            handle.toolbox_start(bad_req),
            Err(Error::InvalidInput(_))
        ));

        // 2. 离线探测、关键帧对齐（含提前取消令牌）与兼容性预检
        let probe = handle
            .toolbox_probe(src.clone())
            .await
            .unwrap()
            .expect("离线探测成功");
        assert!(probe.tracks.len() >= 2);

        let align = handle
            .toolbox_probe_keyframe(src.clone(), 500_000, CancelToken::new())
            .await
            .unwrap()
            .expect("关键帧探测成功");
        assert!(align.has_video);
        assert!(align.aligned_us <= 500_000);

        let cancelled = CancelToken::new();
        cancelled.cancel();
        assert!(matches!(
            handle
                .toolbox_probe_keyframe(src.clone(), 500_000, cancelled)
                .await
                .unwrap(),
            Err(ToolboxError::Cancelled)
        ));

        let remux_req = RemuxRequest {
            input: src.clone(),
            output: Some(dir.join("out.mp4")),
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
        };
        let compat = handle
            .toolbox_check_compatibility(remux_req.clone())
            .await
            .unwrap()
            .expect("兼容性预检成功");
        assert!(compat.compatible);

        // 3. 启动无损转封装并通过事件流等到终态
        let started = handle
            .toolbox_start(ToolboxRequest::Remux(remux_req))
            .expect("启动转封装作业");
        assert_eq!(started.kind, ToolboxJobKind::Remux);
        let done = wait_toolbox_terminal(&mut events, started.id).await;
        assert_eq!(done.status, ToolboxJobStatus::Done);
        assert_eq!(done.outputs, vec![dir.join("out.mp4")]);
        assert!(dir.join("out.mp4").exists());
        assert_eq!(handle.toolbox_job(started.id), Some(done));
        assert!(!handle.toolbox_cancel(started.id).unwrap());
        assert!(!handle.toolbox_cancel(ToolboxJobId(99999)).unwrap());

        // 4. 启动音轨提取作业并核验历史清理
        let audio_idx = probe
            .tracks
            .iter()
            .find(|t| t.kind == solen_app::toolbox::StreamKind::Audio)
            .map(|t| t.index)
            .expect("样本含音频流");
        let ext_started = handle
            .toolbox_start(ToolboxRequest::ExtractAudio(ExtractAudioRequest {
                input: src.clone(),
                output_dir: Some(dir.clone()),
                output_file: None,
                audio_streams: vec![audio_idx],
                format: AudioExportFormat::Auto,
                conflict: ConflictPolicy::AutoNumber,
            }))
            .expect("启动音轨提取作业");
        assert_eq!(ext_started.kind, ToolboxJobKind::ExtractAudio);
        let ext_done = wait_toolbox_terminal(&mut events, ext_started.id).await;
        assert_eq!(ext_done.status, ToolboxJobStatus::Done);
        assert_eq!(ext_done.outputs.len(), 1);
        assert!(ext_done.outputs[0].exists());

        assert_eq!(handle.toolbox_jobs().len(), 2);
        handle.toolbox_clear_finished();
        assert!(handle.toolbox_jobs().is_empty());
    });

    // 5. 关闭服务后拒绝继续启动、取消与扫描
    service.close().unwrap();
    assert!(matches!(
        handle.toolbox_start(ToolboxRequest::Remux(RemuxRequest {
            input: src.clone(),
            output: Some(dir.join("after_close.mp4")),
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
        })),
        Err(Error::Closed)
    ));
    assert!(matches!(
        handle.toolbox_cancel(ToolboxJobId(1)),
        Err(Error::Closed)
    ));
    assert!(matches!(
        rt.block_on(handle.toolbox_probe_keyframe(src, 0, CancelToken::new()))
            .unwrap(),
        Err(ToolboxError::Cancelled)
    ));
}
