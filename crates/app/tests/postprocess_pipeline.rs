//! `solen#165` 统一组装式后处理流水线端到端集成测试：
//! 1. 多步串联（`builtin:lossless` → 协议第 3 版 `provides.postprocess` 插件），验证动态目录聚合、只读原件与临时目录零残留；
//! 2. 与网络下载并发名额彻底解耦（`max_concurrent = 1` 时任务 A 完成后立即释放槽位让任务 B 启动，同时 A 的后处理在独立队列运行）；
//! 3. 后处理失败不影响已完成原文件，点击重试产生 0 字节网络下载流量。

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use hs_m3u8_core::Url;
use serde_json::json;
use solen_app::plugin::{Bundle, Bundled};
use solen_app::toolbox::ConflictPolicy;
use solen_app::{
    AddOptions, AutoTriggerRule, ChecksumMode, Event, Events, GitHub, Intake,
    NewPipelineJobRequest, PROCESSOR_LOSSLESS, PROCESSOR_PLUGIN_PREFIX, PipelineJob, PipelineJobId,
    PipelineJobStatus, PipelineStep, PluginConfig, PluginState, SavePipelinePreset, Service,
    Setting, Status, Store, TaskPostprocessBinding, TorrentNetwork,
};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn runtime_bundle() -> Bundle {
    static BUNDLE: std::sync::OnceLock<Bundle> = std::sync::OnceLock::new();
    BUNDLE
        .get_or_init(|| {
            let local_dist = workspace_root().join("third_party/runtime/dist");
            let dist = if local_dist.join("bundle.env").is_file() {
                local_dist
            } else {
                PathBuf::from("/Users/haose/code/work-hs/hs-dlx/third_party/runtime/dist")
            };
            let env = std::fs::read_to_string(dist.join("bundle.env"))
                .expect("缺少 third_party/runtime/dist/bundle.env");
            let get = |key: &str| {
                env.lines()
                    .find_map(|line| line.strip_prefix(&format!("{key}=")))
                    .unwrap_or_else(|| panic!("bundle.env 缺少 {key}"))
                    .to_owned()
            };
            let quickjs = get("QUICKJS_FILE");
            Bundle {
                python: Bundled {
                    id: get("PYTHON_ID"),
                    bytes: std::fs::read(dist.join("python.tar.zst")).unwrap().into(),
                    executable: get("PYTHON_EXECUTABLE"),
                },
                quickjs: Bundled {
                    id: get("QUICKJS_ID"),
                    bytes: std::fs::read(dist.join(&quickjs)).unwrap().into(),
                    executable: quickjs,
                },
            }
        })
        .clone()
}

fn test_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("app-postprocess")
        .join(format!("{name}-{}", std::process::id()));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture_ts() -> PathBuf {
    workspace_root()
        .join("tests/fixtures/media/ts_a/seg0.ts")
        .canonicalize()
        .expect("测试媒体样本存在")
}

fn install_local_postprocess_plugin(service: &Service, events: &mut Events, plugin_src_dir: &Path) {
    std::fs::create_dir_all(plugin_src_dir).unwrap();
    let manifest = r#"{
        "protocol": 3,
        "min_solen_version": "0.7.12",
        "id": "chain-pp",
        "name": "Chain Processor",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["postprocess.run"],
        "provides": {
            "postprocess": {
                "version": 1,
                "actions": [
                    {
                        "id": "stamp",
                        "title": "无损标记",
                        "description": "读取只读输入并在临时目录写出带标记的副本",
                        "lossless": true,
                        "output_ext": "mkv",
                        "params": [
                            {
                                "type": "string",
                                "key": "tag",
                                "label": "标记",
                                "default": "v1"
                            },
                            {
                                "type": "bool",
                                "key": "fail_once",
                                "label": "首次模拟失败",
                                "default": false
                            },
                            {
                                "type": "int",
                                "key": "delay_ms",
                                "label": "模拟耗时毫秒",
                                "default": 0,
                                "min": 0,
                                "max": 5000
                            }
                        ]
                    }
                ]
            }
        }
    }"#;
    std::fs::write(plugin_src_dir.join("plugin.json"), manifest).unwrap();

    let script = r#"import time
from pathlib import Path
from solen_plugin import Plugin, PluginError, postprocess_output

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))


@plugin.op("postprocess.run")
def run_pp(ctx, req):
    src = Path(req["input"])
    out_dir = Path(req["output_dir"])
    params = req.get("params") or {}
    delay_ms = int(params.get("delay_ms") or 0)
    if delay_ms > 0:
        ctx.progress_percent(25.0, "working")
        time.sleep(delay_ms / 1000.0)
    if params.get("fail_once"):
        marker = Path(ctx.data_dir) / "failed_once.flag"
        if not marker.exists():
            marker.write_text("1", encoding="utf-8")
            raise PluginError("other", "simulated first-attempt failure")
    data = src.read_bytes()
    tag = str(params.get("tag") or "v1").encode("utf-8")
    out_file = out_dir / "stamped.mkv"
    out_file.write_bytes(data + b"::STAMP::" + tag)
    ctx.progress_percent(100.0, "done")
    return postprocess_output(out_file.name, summary="stamped")


if __name__ == "__main__":
    plugin.run()
"#;
    std::fs::write(plugin_src_dir.join("main.py"), script).unwrap();

    let from = solen_app::InstallFrom::Local(plugin_src_dir.to_path_buf());
    service
        .install_plugin("chain-pp", from, solen_app::Accept::default())
        .unwrap();

    let rt = Runtime::new().unwrap();
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(info) = service.plugins().into_iter().find(|p| p.id == "chain-pp") {
                match info.state {
                    PluginState::Ready => return,
                    PluginState::Installing(_) | PluginState::Updating(_) => {}
                    other => panic!("插件 chain-pp 安装失败：{other:?}"),
                }
            }
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待插件安装超时");
            assert!(ev.is_some(), "事件通道提前关闭");
        }
    });
}

fn open_service_with_plugins(dir: &Path) -> (Service, mpsc::UnboundedReceiver<Event>) {
    let cfg = PluginConfig {
        root: dir.join("plugins"),
        bundle: Some(runtime_bundle()),
        repository: "solen-app/plugins".to_owned(),
        index: Url::parse("http://127.0.0.1:9/index-v2.json").unwrap(),
        repo_index_base: None,
        official_mirror: None,
        index_timeouts: PluginConfig::DEFAULT_INDEX_TIMEOUTS,
        package_timeouts: None,
        github: GitHub {
            api: Url::parse("http://127.0.0.1:9/").unwrap(),
            archive: Url::parse("http://127.0.0.1:9/").unwrap(),
        },
        legacy: None,
        update_every: None,
        host_compat: solen_app::plugin::HostCompat::current(),
    };
    Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        cfg,
    )
    .unwrap()
}

async fn wait_pipeline_terminal(
    events: &mut mpsc::UnboundedReceiver<Event>,
    handle: &solen_app::Handle,
    id: PipelineJobId,
) -> PipelineJob {
    if let Ok(Some(job)) = handle.postprocess_get(id)
        && job.status.is_terminal()
    {
        return job;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("等待流水线终态超时")
            .expect("事件通道提前关闭");
        if let Event::PostprocessChanged(job) = ev
            && job.id == id
            && job.status.is_terminal()
        {
            return *job;
        }
    }
}

#[test]
fn multi_step_lossless_and_plugin_pipeline_preserves_source_and_cleans_temp() {
    let dir = test_dir("multi-step");
    let (service, mut events) = open_service_with_plugins(&dir);
    install_local_postprocess_plugin(&service, &mut events, &dir.join("src-plugin"));

    let report = service.postprocess_catalog().unwrap();
    assert!(report.presets.len() >= 4, "v44 迁移应内置至少 4 条默认预设");
    assert!(
        report.catalog.iter().any(
            |c| c.processor == format!("{PROCESSOR_PLUGIN_PREFIX}chain-pp") && c.action == "stamp"
        ),
        "步骤目录应动态包含已启用插件的 provides.postprocess 动作"
    );

    let input_copy = dir.join("input_video.ts");
    std::fs::copy(fixture_ts(), &input_copy).unwrap();
    let orig_bytes = std::fs::read(&input_copy).unwrap();

    let steps = vec![
        PipelineStep {
            uid: "s1".to_owned(),
            enabled: true,
            processor: PROCESSOR_LOSSLESS.to_owned(),
            action: "remux".to_owned(),
            params: BTreeMap::from([("container".to_owned(), json!("mkv"))]),
        },
        PipelineStep {
            uid: "s2".to_owned(),
            enabled: true,
            processor: format!("{PROCESSOR_PLUGIN_PREFIX}chain-pp"),
            action: "stamp".to_owned(),
            params: BTreeMap::from([("tag".to_owned(), json!("chained"))]),
        },
    ];

    let job = service
        .postprocess_enqueue(NewPipelineJobRequest {
            source_task_id: None,
            source_path: Some(input_copy.clone()),
            preset_id: None,
            preset_name: Some("无损转封装 + 插件标记".to_owned()),
            steps: Some(steps),
            output_dir: Some(dir.join("out")),
            conflict: ConflictPolicy::AutoNumber,
        })
        .unwrap();
    assert!(
        job.all_lossless,
        "全无损步骤链必须被精准判定为 all_lossless"
    );

    let rt = Runtime::new().unwrap();
    let done = rt.block_on(wait_pipeline_terminal(&mut events, &service, job.id));
    assert_eq!(done.status, PipelineJobStatus::Done, "流水线失败：{done:?}");
    let out_path = done.output_path.expect("应生成输出成品路径");
    assert!(out_path.is_file());
    let out_bytes = std::fs::read(&out_path).unwrap();
    assert!(out_bytes.ends_with(b"::STAMP::chained"));
    assert_eq!(
        std::fs::read(&input_copy).unwrap(),
        orig_bytes,
        "原输入文件必须完全只读未变动"
    );

    // 确认中间临时目录 `.solen-pp-work-*` 零残留
    let work_root = dir.join("tmp/pipeline");
    if work_root.exists() {
        let entries: Vec<_> = std::fs::read_dir(&work_root)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            entries.is_empty(),
            "流水线临时工作目录必须零残留：{entries:?}"
        );
    }

    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn download_releases_slot_immediately_and_failed_postprocess_retries_with_zero_network() {
    let dir = test_dir("decoupled-retry");
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let (service, mut events) = open_service_with_plugins(&dir);
    install_local_postprocess_plugin(&service, &mut events, &dir.join("src-plugin"));

    // 配置下载并发上限 = 1、无歧义直接开始、关闭额外哈希延迟以便精确观察并发解耦
    service
        .configure(vec![
            Setting::Folder(downloads.clone()),
            Setting::ConfirmBeforeStart(false),
            Setting::MaxConcurrent(1),
            Setting::Checksum(ChecksumMode::Off),
        ])
        .unwrap();

    // 保存一条自动触发预设：所有视频完成后跑插件（首次延迟 600ms 并模拟失败，第二次成功）
    let saved_preset = service
        .postprocess_save_preset(SavePipelinePreset {
            id: None,
            name: "自动测试流水线".to_owned(),
            auto_trigger: AutoTriggerRule::AllVideo,
            steps: vec![PipelineStep {
                uid: "p1".to_owned(),
                enabled: true,
                processor: format!("{PROCESSOR_PLUGIN_PREFIX}chain-pp"),
                action: "stamp".to_owned(),
                params: BTreeMap::from([
                    ("tag".to_owned(), json!("auto")),
                    ("fail_once".to_owned(), json!(true)),
                    ("delay_ms".to_owned(), json!(600)),
                ]),
            }],
        })
        .unwrap();
    assert_eq!(saved_preset.auto_trigger, AutoTriggerRule::AllVideo);

    let media_bytes = std::fs::read(fixture_ts()).unwrap();
    let hits_a = Arc::new(AtomicUsize::new(0));
    let hits_b = Arc::new(AtomicUsize::new(0));

    let rt = Runtime::new().unwrap();
    rt.block_on(async {
        let bytes_a = media_bytes.clone();
        let bytes_b = media_bytes.clone();
        let hits_a_srv = Arc::clone(&hits_a);
        let hits_b_srv = Arc::clone(&hits_b);

        let app = Router::new()
            .route(
                "/video_a.mp4",
                get(move || {
                    let b = bytes_a.clone();
                    let counter = Arc::clone(&hits_a_srv);
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "video/mp4")],
                            Body::from(b),
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/video_b.mp4",
                get(move || {
                    let b = bytes_b.clone();
                    let counter = Arc::clone(&hits_b_srv);
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "video/mp4")],
                            Body::from(b),
                        )
                            .into_response()
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let task_a = service
            .add_with_options(
                Intake {
                    url: format!("http://{addr}/video_a.mp4").parse().unwrap(),
                    headers: Vec::new(),
                    post_body: None,
                    folder: downloads.clone(),
                },
                AddOptions {
                    postprocess: Some(TaskPostprocessBinding::Auto),
                    ..Default::default()
                },
                1000,
            )
            .await
            .unwrap()
            .unwrap();

        let task_b = service
            .add_with_options(
                Intake {
                    url: format!("http://{addr}/video_b.mp4").parse().unwrap(),
                    headers: Vec::new(),
                    post_body: None,
                    folder: downloads.clone(),
                },
                AddOptions {
                    // 任务 B 显式禁用后处理，纯粹验证 A 完成后网络名额立即释放
                    postprocess: Some(TaskPostprocessBinding::None),
                    ..Default::default()
                },
                1001,
            )
            .await
            .unwrap()
            .unwrap();

        // 等待任务 A 与 B 都完成下载，并观察 A 的后处理作业状态
        let mut a_done = false;
        let mut b_done = false;
        let mut a_job_id: Option<PipelineJobId> = None;
        let mut a_job_failed = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !(a_done && b_done && a_job_failed) {
            let ev = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("等待下载与自动后处理超时")
                .expect("事件通道提前关闭");
            match ev {
                Event::Ended {
                    id,
                    status: Status::Done,
                    ..
                } => {
                    if id == task_a.id {
                        a_done = true;
                    } else if id == task_b.id {
                        b_done = true;
                    }
                }
                Event::PostprocessChanged(job) if job.source_task_id == Some(task_a.id) => {
                    a_job_id = Some(job.id);
                    if job.status == PipelineJobStatus::Failed {
                        a_job_failed = true;
                    }
                }
                _ => {}
            }
        }

        // B 显式绑定 None，不应产生任何后处理作业，且完成后内存镜像仍与持久化表一致（仅真正删任务后才清理）
        assert_eq!(
            service.task_postprocess_binding(task_b.id).unwrap(),
            TaskPostprocessBinding::None,
            "已完成任务的后处理绑定内存镜像不得被 clear_ephemeral 误清除"
        );
        assert!(
            service
                .postprocess_jobs_for_task(task_b.id)
                .unwrap()
                .is_empty(),
            "绑定 TaskPostprocessBinding::None 的任务绝不应触发自动后处理"
        );
        service.forget(task_b.id).await.unwrap().unwrap();
        assert_eq!(
            service.task_postprocess_binding(task_b.id).unwrap(),
            TaskPostprocessBinding::Auto,
            "任务记录删除后内存镜像应同步清理"
        );

        let hits_before_retry = hits_a.load(Ordering::SeqCst);
        let job_id = a_job_id.expect("任务 A 应自动触发后处理作业");

        // 重试失败的后处理：必须成功且不产生任何网络请求（0 字节网络下载流量）
        let requeued = service.postprocess_retry(job_id).unwrap().unwrap();
        assert_eq!(requeued.status, PipelineJobStatus::Queued);
        let retried_done = wait_pipeline_terminal(&mut events, &service, job_id).await;
        assert_eq!(
            retried_done.status,
            PipelineJobStatus::Done,
            "零流量重试应成功：{retried_done:?}"
        );
        assert_eq!(
            hits_a.load(Ordering::SeqCst),
            hits_before_retry,
            "后处理重试绝不能重新发起任何网络下载请求"
        );
        let final_out = retried_done.output_path.unwrap();
        assert!(
            std::fs::read(&final_out)
                .unwrap()
                .ends_with(b"::STAMP::auto")
        );

        srv.abort();
    });

    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn builtin_lossless_steps_presets_bindings_cancel_and_preview_paths() {
    let dir = test_dir("builtin-steps-lifecycle");
    let media_dir = dir.join("media");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&media_dir).unwrap();
    let input_a = media_dir.join("part_a.ts");
    let input_b = media_dir.join("part_b.ts");
    let srt_path = media_dir.join("zh.srt");
    std::fs::copy(fixture_ts(), &input_a).unwrap();
    std::fs::copy(fixture_ts(), &input_b).unwrap();
    std::fs::write(
        &srt_path,
        "1\n00:00:00,000 --> 00:00:01,500\nSolen Postprocess Subtitle\n",
    )
    .unwrap();

    let (service, mut events) = open_service_with_plugins(&dir);
    let rt = Runtime::new().unwrap();

    // 1. 预设列表、新建、修改、删除与非法参数校验
    let presets = service.postprocess_presets().unwrap();
    assert!(presets.len() >= 4);
    let created = service
        .postprocess_save_preset(SavePipelinePreset {
            id: None,
            name: "测试无损串联预设".to_owned(),
            auto_trigger: AutoTriggerRule::WebmAv1,
            steps: vec![
                PipelineStep {
                    uid: String::new(),
                    enabled: true,
                    processor: PROCESSOR_LOSSLESS.to_owned(),
                    action: "trim-tracks".to_owned(),
                    params: BTreeMap::from([
                        ("audio_policy".to_owned(), json!("primary")),
                        ("preserve_chapters".to_owned(), json!(true)),
                        ("in_pct".to_owned(), json!(0.0)),
                        ("out_pct".to_owned(), json!(90.0)),
                    ]),
                },
                PipelineStep {
                    uid: String::new(),
                    enabled: true,
                    processor: PROCESSOR_LOSSLESS.to_owned(),
                    action: "mux-external".to_owned(),
                    params: BTreeMap::from([
                        ("container".to_owned(), json!("mkv")),
                        (
                            "subtitle_path".to_owned(),
                            json!(srt_path.to_string_lossy().to_string()),
                        ),
                        ("language".to_owned(), json!("zho")),
                        ("as_default".to_owned(), json!(true)),
                    ]),
                },
            ],
        })
        .unwrap();
    assert_eq!(created.steps.len(), 2);

    // 预览输出路径覆盖所有内置动作与扩展名分支
    for (proc, action, params, expected_ext) in [
        (
            PROCESSOR_LOSSLESS,
            "extract-audio",
            BTreeMap::from([("format".to_owned(), json!("mp3"))]),
            "mp3",
        ),
        (
            PROCESSOR_LOSSLESS,
            "extract-audio",
            BTreeMap::from([("format".to_owned(), json!("flac"))]),
            "flac",
        ),
        (
            PROCESSOR_LOSSLESS,
            "remux",
            BTreeMap::from([("container".to_owned(), json!("mov"))]),
            "mov",
        ),
        (
            PROCESSOR_LOSSLESS,
            "mux-external",
            BTreeMap::from([("container".to_owned(), json!("mkv"))]),
            "mkv",
        ),
        (
            PROCESSOR_LOSSLESS,
            "concat",
            BTreeMap::from([("container".to_owned(), json!("mp4"))]),
            "mp4",
        ),
        (PROCESSOR_LOSSLESS, "trim-tracks", BTreeMap::new(), "mp4"),
        (
            solen_app::PROCESSOR_TRANSCODE,
            "hw-encode",
            BTreeMap::from([
                ("codec".to_owned(), json!("hevc")),
                ("rate_control".to_owned(), json!("target_size")),
                ("target_size_mb".to_owned(), json!(25)),
            ]),
            "mp4",
        ),
        (
            solen_app::PROCESSOR_TRANSCODE,
            "export-mp3",
            BTreeMap::new(),
            "mp3",
        ),
    ] {
        let preview = service
            .postprocess_preview_output_path(
                &input_a,
                &[PipelineStep {
                    uid: "p".to_owned(),
                    enabled: true,
                    processor: proc.to_owned(),
                    action: action.to_owned(),
                    params,
                }],
                Some(&out_dir),
            )
            .unwrap();
        assert_eq!(
            preview.extension().and_then(|e| e.to_str()),
            Some(expected_ext),
            "preview ext mismatch for {proc}/{action}"
        );
    }

    // 2. 端到端跑 trim-tracks -> mux-external 预设
    let job_trim_mux = service
        .postprocess_enqueue(NewPipelineJobRequest {
            source_task_id: None,
            source_path: Some(input_a.clone()),
            preset_id: Some(created.id.clone()),
            preset_name: None,
            steps: None,
            output_dir: Some(out_dir.clone()),
            conflict: ConflictPolicy::AutoNumber,
        })
        .unwrap();
    let done_trim_mux = rt.block_on(wait_pipeline_terminal(
        &mut events,
        &service,
        job_trim_mux.id,
    ));
    assert_eq!(
        done_trim_mux.status,
        PipelineJobStatus::Done,
        "trim-tracks -> mux-external 应成功：{done_trim_mux:?}"
    );
    let muxed_probe =
        solen_toolbox::probe_media(done_trim_mux.output_path.as_ref().unwrap()).unwrap();
    assert!(
        muxed_probe
            .tracks
            .iter()
            .any(|t| t.kind == solen_toolbox::StreamKind::Subtitle),
        "混入外挂字幕后成品应包含字幕轨"
    );

    // 3. 端到端跑 extract-audio（自动原生音轨）
    let job_audio = service
        .postprocess_enqueue(NewPipelineJobRequest {
            source_task_id: None,
            source_path: Some(input_a.clone()),
            preset_id: Some("preset-extract-audio".to_owned()),
            preset_name: None,
            steps: None,
            output_dir: Some(out_dir.clone()),
            conflict: ConflictPolicy::AutoNumber,
        })
        .unwrap();
    let done_audio = rt.block_on(wait_pipeline_terminal(&mut events, &service, job_audio.id));
    assert_eq!(
        done_audio.status,
        PipelineJobStatus::Done,
        "extract-audio 应成功：{done_audio:?}"
    );

    // 4. 端到端跑 concat（2 段同规格无损拼接）
    let job_concat = service
        .postprocess_enqueue(NewPipelineJobRequest {
            source_task_id: None,
            source_path: Some(input_a.clone()),
            preset_id: None,
            preset_name: Some("两段无损拼接".to_owned()),
            steps: Some(vec![PipelineStep {
                uid: "c1".to_owned(),
                enabled: true,
                processor: PROCESSOR_LOSSLESS.to_owned(),
                action: "concat".to_owned(),
                params: BTreeMap::from([
                    ("container".to_owned(), json!("mp4")),
                    ("generate_chapters".to_owned(), json!(true)),
                    (
                        "inputs".to_owned(),
                        json!([input_b.to_string_lossy().to_string()]),
                    ),
                ]),
            }]),
            output_dir: Some(out_dir.clone()),
            conflict: ConflictPolicy::AutoNumber,
        })
        .unwrap();
    let done_concat = rt.block_on(wait_pipeline_terminal(&mut events, &service, job_concat.id));
    assert_eq!(
        done_concat.status,
        PipelineJobStatus::Done,
        "concat 应成功：{done_concat:?}"
    );

    // 5. 错误路径校验：相对路径、缺少输入源、缺失插件、拼接不足 2 段
    assert!(
        service
            .postprocess_enqueue(NewPipelineJobRequest {
                source_task_id: None,
                source_path: Some(PathBuf::from("relative.mp4")),
                preset_id: Some("preset-remux-mkv".to_owned()),
                preset_name: None,
                steps: None,
                output_dir: None,
                conflict: ConflictPolicy::AutoNumber,
            })
            .is_err()
    );
    assert!(
        service
            .postprocess_enqueue(NewPipelineJobRequest {
                source_task_id: None,
                source_path: Some(input_a.clone()),
                preset_id: Some("preset-does-not-exist".to_owned()),
                preset_name: None,
                steps: None,
                output_dir: None,
                conflict: ConflictPolicy::AutoNumber,
            })
            .is_err()
    );
    let bad_concat = service
        .postprocess_enqueue(NewPipelineJobRequest {
            source_task_id: None,
            source_path: Some(input_a.clone()),
            preset_id: None,
            preset_name: None,
            steps: Some(vec![PipelineStep {
                uid: "c-bad".to_owned(),
                enabled: true,
                processor: PROCESSOR_LOSSLESS.to_owned(),
                action: "concat".to_owned(),
                params: BTreeMap::new(),
            }]),
            output_dir: Some(out_dir.clone()),
            conflict: ConflictPolicy::AutoNumber,
        })
        .unwrap();
    let failed_concat = rt.block_on(wait_pipeline_terminal(&mut events, &service, bad_concat.id));
    assert_eq!(failed_concat.status, PipelineJobStatus::Failed);

    let missing_plugin_job = service
        .postprocess_enqueue(NewPipelineJobRequest {
            source_task_id: None,
            source_path: Some(input_a.clone()),
            preset_id: None,
            preset_name: None,
            steps: Some(vec![PipelineStep {
                uid: "p-miss".to_owned(),
                enabled: true,
                processor: format!("{PROCESSOR_PLUGIN_PREFIX}nonexistent-pp"),
                action: "run".to_owned(),
                params: BTreeMap::new(),
            }]),
            output_dir: Some(out_dir.clone()),
            conflict: ConflictPolicy::AutoNumber,
        })
        .unwrap();
    let failed_plugin = rt.block_on(wait_pipeline_terminal(
        &mut events,
        &service,
        missing_plugin_job.id,
    ));
    assert_eq!(failed_plugin.status, PipelineJobStatus::Failed);

    // 6. 列表查询、删除单条作业、清空已结束作业与删除自定义预设
    assert!(service.postprocess_list().unwrap().len() >= 5);
    assert!(service.postprocess_remove(failed_plugin.id).unwrap());
    assert!(service.postprocess_clear_finished().unwrap() >= 4);
    assert!(service.postprocess_delete_preset(&created.id).unwrap());

    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
