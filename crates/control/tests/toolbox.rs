//! 本机控制协议离线无损工具箱端点（`toolbox.*`）端到端测试。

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
fn control_protocol_drives_offline_toolbox_probe_check_remux_and_rejects_relative_paths() {
    static SEQ: AtomicU32 = AtomicU32::new(1);
    let dir = std::env::temp_dir().join(format!(
        "solen-control-toolbox-{}-{}",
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

    let sample_ts = workspace_root().join("tests/fixtures/media/ts_a/seg0.ts");
    let out_mkv = dir.join("via-control.mkv");

    let rt = Runtime::new().unwrap();
    rt.block_on(async {
        let mut cli = Client::connect(&addr).await;
        cli.call("auth", json!({ "token": token })).await.unwrap();

        // 1. 拒绝相对路径
        let bad = cli
            .call("toolbox.probe", json!({ "path": "relative/video.mp4" }))
            .await;
        assert!(bad.is_err(), "相对路径必须被拒绝");

        // 2. 离线探测真实 TS 样本
        let probed = cli
            .call("toolbox.probe", json!({ "path": sample_ts }))
            .await
            .unwrap();
        let tracks = probed["probe"]["tracks"].as_array().expect("tracks array");
        assert!(tracks.len() >= 2, "样本应包含视频与音频轨");

        // 3. 离线关键帧对齐探测
        let kf = cli
            .call(
                "toolbox.keyframe",
                json!({ "path": sample_ts, "startMs": 500 }),
            )
            .await
            .unwrap();
        assert_eq!(kf["align"]["hasVideo"], true);
        assert!(kf["align"]["alignedUs"].as_i64().unwrap() <= 500_000);

        // 4. 容器兼容性预检
        let checked = cli
            .call(
                "toolbox.check",
                json!({
                    "request": {
                        "input": sample_ts,
                        "output": out_mkv,
                        "container": "mkv"
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(checked["report"]["compatible"], true);

        // 5. 触发离线无损转封装并等待终态
        let started = cli
            .call(
                "toolbox.start",
                json!({
                    "request": {
                        "kind": "remux",
                        "input": sample_ts,
                        "output": out_mkv,
                        "container": "mkv",
                        "conflict": "fail"
                    }
                }),
            )
            .await
            .unwrap();
        let job_id = started["job"]["id"].as_u64().expect("job id");

        let done_notice = cli
            .until(|method, params| {
                method == "toolbox.changed"
                    && params["job"]["id"] == job_id
                    && params["job"]["status"] == "done"
            })
            .await;
        assert_eq!(done_notice["job"]["outputs"][0].as_str(), out_mkv.to_str());
        assert!(out_mkv.exists());

        let got = cli
            .call("toolbox.get", json!({ "id": job_id }))
            .await
            .unwrap();
        assert_eq!(got["job"]["status"], "done");

        // 6. 列表应包含刚完成的作业
        let listed = cli.call("toolbox.list", json!({})).await.unwrap();
        assert!(
            listed["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|j| j["id"] == job_id)
        );
    });

    drop(server);
    let _ = service.close();
    let _ = std::fs::remove_dir_all(&dir);
}
