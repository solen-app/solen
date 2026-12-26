//! 本机 JSON-RPC 2.0 控制协议后处理扩展（`postprocess.*`、`tasks.add`、`tasks.paste`）端到端测试。

mod client;

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::json;
use solen_app::{PluginConfig, Service, Store};
use solen_control::{Host, Options, Quitting, Server, new_token};
use tokio::runtime::Runtime;
use tokio::sync::oneshot;

use self::client::Client;

struct IdleHost;

impl Host for IdleHost {
    fn quit(&self, _force: bool) -> oneshot::Receiver<Quitting> {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(Quitting::Leaving);
        rx
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

#[test]
fn control_protocol_postprocess_presets_enqueue_cancel_and_paste_validation() {
    static SEQ: AtomicU32 = AtomicU32::new(1);
    let dir = std::env::temp_dir().join(format!(
        "solen-control-postprocess-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let store = Store::open(&dir.join("tasks.sqlite")).unwrap();
    let (service, _events) = Service::new(
        store,
        NonZeroUsize::new(4).unwrap(),
        solen_app::TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig::without_plugins(dir.join("plugins")),
    )
    .unwrap();
    let token = new_token().unwrap();
    let server = Server::start(
        solen_app::Handle::clone(&service),
        Arc::new(IdleHost),
        Options {
            port: 0,
            token: token.clone(),
            folder: downloads.clone(),
            file: dir.join("control.json"),
        },
    )
    .unwrap();
    let addr = format!("ws://127.0.0.1:{}/v1", server.port());

    let sample_copy = dir.join("sample.ts");
    std::fs::copy(
        workspace_root().join("tests/fixtures/media/ts_a/seg0.ts"),
        &sample_copy,
    )
    .unwrap();

    let rt = Runtime::new().unwrap();
    rt.block_on(async {
        let mut cli = Client::connect(&addr).await;
        cli.call("auth", json!({ "token": token })).await.unwrap();

        // 1. 列出内置预设与步骤目录
        let listed = cli.call("postprocess.presets", json!({})).await.unwrap();
        let presets = listed["presets"].as_array().unwrap();
        let catalog = listed["catalog"].as_array().unwrap();
        assert!(presets.len() >= 4);
        assert!(catalog.iter().any(|c| c["processor"] == "builtin:lossless"));
        assert!(
            catalog
                .iter()
                .any(|c| c["processor"] == "builtin:transcode")
        );

        // 2. 新建并保存自定义预设
        let saved = cli
            .call(
                "postprocess.savePreset",
                json!({
                    "preset": {
                        "name": "RPC 快速转封装",
                        "autoTrigger": { "kind": "manual" },
                        "steps": [
                            {
                                "processor": "builtin:lossless",
                                "action": "remux",
                                "params": { "container": "mkv" }
                            }
                        ]
                    }
                }),
            )
            .await
            .unwrap();
        let preset_id = saved["preset"]["id"].as_str().unwrap().to_owned();

        // 3. tasks.paste / tasks.add 拒绝同时传入 postprocess_preset 与 postprocess
        let conflict_err = cli
            .call(
                "tasks.paste",
                json!({
                    "text": "https://example.com/a.mp4",
                    "postprocess_preset": preset_id,
                    "postprocess": [
                        { "processor": "builtin:lossless", "action": "remux", "params": {} }
                    ]
                }),
            )
            .await;
        assert!(conflict_err.is_err(), "同时传 preset 和 steps 必须报错");

        // 4. postprocess.enqueue 提交本地文件并等待终态 Done
        let enq = cli
            .call(
                "postprocess.enqueue",
                json!({
                    "sourcePath": sample_copy,
                    "presetId": preset_id,
                    "outputDir": downloads,
                }),
            )
            .await
            .unwrap();
        let job_id = enq["job"]["id"].as_i64().unwrap();
        assert_eq!(enq["job"]["allLossless"], true);

        let final_job = cli
            .until(|method, params| {
                method == "postprocess.changed"
                    && params["job"]["id"].as_i64() == Some(job_id)
                    && matches!(
                        params["job"]["status"].as_str(),
                        Some("done" | "failed" | "cancelled")
                    )
            })
            .await["job"]
            .clone();
        assert_eq!(final_job["status"], "done", "作业应成功：{final_job}");
        let out_path = PathBuf::from(final_job["outputPath"].as_str().unwrap());
        assert!(out_path.is_file());

        // 5. postprocess.cancel 对已结束作业幂等返回 false
        let cancelled = cli
            .call("postprocess.cancel", json!({ "id": job_id }))
            .await
            .unwrap();
        assert_eq!(cancelled["cancelled"], false);

        // 6. 删除自定义预设
        let del = cli
            .call("postprocess.deletePreset", json!({ "id": preset_id }))
            .await
            .unwrap();
        assert_eq!(del["deleted"], true);
    });

    drop(server);
    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
