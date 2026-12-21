//! 控制协议的端到端测试：真实的任务服务与 SQLite 文件，客户端经真实的 WebSocket 连接。服务与控制协议各带 tokio
//! 运行时，在测试自己的运行时外面建、外面丢弃。

mod client;

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::http::header;
use axum::response::IntoResponse as _;
use futures_util::SinkExt as _;
use serde_json::{Value, json};
use solen_app::{Service, Store, TaskId};
use solen_control::{Host, Options, Quitting, Server, new_token};
use tokio::runtime::Runtime;
use tokio::sync::oneshot;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::{Error, Message};

use self::client::Client;

/// 有任务在运行：不强制时不退出。
struct Busy;

impl Host for Busy {
    fn quit(&self, force: bool) -> oneshot::Receiver<Quitting> {
        let (sender, receiver) = oneshot::channel();
        let quitting = if force {
            Quitting::Leaving
        } else {
            Quitting::Busy {
                tasks: 2,
                recording: true,
            }
        };
        sender.send(quitting).unwrap();
        receiver
    }
}

struct Rig {
    /// 先于服务释放
    server: Option<Server>,
    service: Service,
    rt: Runtime,
    dir: PathBuf,
    token: String,
}

impl Rig {
    fn new() -> Rig {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "solen-control-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (service, _events) = Service::new(
            Store::open(&dir.join("tasks.sqlite")).unwrap(),
            NonZeroUsize::new(8).unwrap(),
            solen_app::TorrentNetwork::Loopback {
                public_trackers: Vec::new(),
            },
            solen_app::pikpak::Endpoints::official(),
            solen_app::PluginConfig::without_plugins(dir.join("plugins")),
        )
        .unwrap();
        service.set_proxy(&hs_m3u8_core::Proxy::Direct).unwrap();
        let token = new_token().unwrap();
        let options = Options {
            port: 0,
            token: token.clone(),
            folder: dir.join("downloads"),
            file: dir.join("control.json"),
        };
        std::fs::create_dir_all(&options.folder).unwrap();
        let server =
            Server::start(solen_app::Handle::clone(&service), Arc::new(Busy), options).unwrap();
        Rig {
            server: Some(server),
            service,
            rt: Runtime::new().unwrap(),
            dir,
            token,
        }
    }

    fn server(&self) -> &Server {
        self.server.as_ref().unwrap()
    }

    fn address(&self) -> String {
        format!("ws://127.0.0.1:{}/v1", self.server().port())
    }

    /// 连上并通过鉴权。
    async fn client(&self) -> Client {
        let mut client = Client::connect(&self.address()).await;
        client
            .call("auth", json!({ "token": self.token }))
            .await
            .unwrap();
        client
    }

    /// 等通过了鉴权的连接数变为 `count`。
    async fn connected(&self, count: usize) {
        let mut connected = self.server().connected();
        tokio::time::timeout(
            Duration::from_secs(60),
            connected.wait_for(|now| *now == count),
        )
        .await
        .expect("连接数没有变")
        .unwrap();
    }

    /// 一个暂停了的任务：地址连不上，暂停时还在重试。
    async fn paused(&self, client: &mut Client) -> i64 {
        // 随即释放的端口上没有服务
        let free = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let pasted = client
            .call(
                "tasks.paste",
                json!({ "text": format!("http://{free}/a.mp4") }),
            )
            .await
            .unwrap();
        let id = pasted["lines"][0]["id"].as_i64().unwrap();
        let pause = json!({ "id": id, "action": "pause" });
        client.call("tasks.act", pause).await.unwrap();
        client
            .until(|method, params| method == "task.ended" && params["status"]["kind"] == "paused")
            .await;
        id
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        drop(self.server.take());
        self.service.close().unwrap();
        // 留下的临时目录不影响别的测试
        let _removed = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn only_the_token_lets_a_connection_in() {
    let rig = Rig::new();
    let file = rig.dir.join("control.json");
    let told: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(told["port"], rig.server().port());
    assert_eq!(told["token"], rig.token);
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&file).unwrap().permissions())
            & 0o777,
        0o600
    );
    rig.rt.block_on(async {
        // 浏览器里的网页发起的，带着对的令牌也不收
        let mut request = rig.address().into_client_request().unwrap();
        request
            .headers_mut()
            .insert("origin", "https://example.com".parse().unwrap());
        match connect_async(request).await {
            Err(Error::Http(response)) => assert_eq!(response.status(), 403),
            other => panic!("应当拒绝：{:?}", other.map(drop)),
        }
        let wrong = "0".repeat(rig.token.len());
        for (method, params) in [
            ("auth", json!({ "token": wrong })),
            ("auth", json!({ "token": "" })),
            ("tasks.list", json!({})),
        ] {
            let mut client = Client::connect(&rig.address()).await;
            assert_eq!(
                client.call(method, params).await,
                Err("unauthorized".to_owned())
            );
            assert_eq!(client.receive().await, None);
        }
        assert_eq!(*rig.server().connected().borrow(), 0);
        let mut client = rig.client().await;
        let listed = client.call("tasks.list", json!({})).await;
        assert_eq!(listed, Ok(json!({ "tasks": [] })));
        rig.connected(1).await;
    });
    let mut rig = rig;
    drop(rig.server.take());
    assert!(!file.exists());
}

#[test]
fn connections_and_messages_are_limited() {
    let rig = Rig::new();
    rig.rt.block_on(async {
        let mut clients = Vec::new();
        for _ in 0..8 {
            clients.push(rig.client().await);
        }
        let mut ninth = Client::connect(&rig.address()).await;
        assert_eq!(
            ninth.call("auth", json!({ "token": rig.token })).await,
            Err("too-many-connections".to_owned())
        );
        assert_eq!(ninth.receive().await, None);
        // 超过 1 MiB 的消息：断开这个连接，名额随之让出
        let mut client = clients.pop().unwrap();
        let text = "a".repeat((1 << 20) + 1);
        // 服务端读到一半就断开，这一条可能发不完
        let _sent = client.socket.send(Message::Text(text.into())).await;
        assert_eq!(client.receive().await, None);
        rig.connected(7).await;
        let mut client = rig.client().await;
        // 差一点到上限的照收
        let text = "a".repeat((1 << 20) - 200);
        let pasted = client
            .call("tasks.paste", json!({ "text": text }))
            .await
            .unwrap();
        assert_eq!(pasted["lines"][0]["error"]["message"], "invalid-input");
    });
}

#[test]
fn connections_without_the_token_do_not_keep_others_out() {
    let rig = Rig::new();
    rig.rt.block_on(async {
        let mut client = rig.client().await;
        // 占满还没通过鉴权的名额：什么都不发的，与升级了而不鉴权的
        let mut idle = Vec::new();
        let mut silent = Vec::new();
        for _ in 0..16 {
            let address = ("127.0.0.1", rig.server().port());
            idle.push(tokio::net::TcpStream::connect(address).await.unwrap());
            silent.push(Client::connect(&rig.address()).await);
        }
        // 已连上的不受影响，新来的等它们到时
        client.call("tasks.list", json!({})).await.unwrap();
        rig.client().await;
    });
}

#[test]
fn a_client_that_stops_reading_is_disconnected() {
    let rig = Rig::new();
    rig.rt.block_on(async {
        let mut client = rig.client().await;
        let id = rig.paused(&mut client).await;
        // 每次换请求头发一个带着它的事件；客户端不收，积满本机的收发缓冲与待发的 1024 条即断开
        let filler = "a".repeat(8 << 10);
        let mut sent = 0;
        while *rig.server().connected().borrow() == 1 {
            rig.service
                .set_headers(TaskId(id), vec![("X-Filler".into(), filler.clone())])
                .unwrap();
            sent += 1;
            assert!(sent < 20_000, "一直没有断开");
        }
        // 断开之后重连，重新取得一份
        let mut client = rig.client().await;
        let task = client.call("tasks.get", json!({ "id": id })).await.unwrap();
        assert_eq!(task["task"]["headers"][0][1], filler);
    });
}

#[test]
fn a_snapshot_fits_between_the_events_around_it() {
    let rig = Rig::new();
    let mut client = rig.rt.block_on(rig.client());
    let id = rig.rt.block_on(rig.paused(&mut client));
    let version = |task: &Value| -> Option<u32> { task["headers"][0][1].as_str()?.parse().ok() };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for version in 1..=500 {
                rig.service
                    .set_headers(TaskId(id), vec![("X-Version".into(), version.to_string())])
                    .unwrap();
            }
        });
        rig.rt.block_on(async {
            // 照收到的事件推出的此刻的值，快照须与它相同：新了是丢了先后，旧了是漏转发
            let mut current = 0;
            while current < 500 {
                client.notices.clear();
                let got = client.call("tasks.get", json!({ "id": id })).await.unwrap();
                for (method, params) in &client.notices {
                    if method == "task.changed"
                        && let Some(next) = version(&params["task"])
                    {
                        assert_eq!(next, current + 1);
                        current = next;
                    }
                }
                assert_eq!(version(&got["task"]).unwrap_or(0), current);
            }
        });
    });
}

#[test]
fn quitting_is_answered_before_the_connection_closes() {
    let mut rig = Rig::new();
    let mut client = rig.rt.block_on(async {
        let mut client = rig.client().await;
        let asked = client.call("app.quit", json!({})).await;
        assert_eq!(
            asked,
            Ok(json!({ "quitting": false, "reason": "busy", "tasks": 2, "recording": true }))
        );
        let id = client.send("app.quit", json!({ "force": true })).await;
        // 发出的请求先到再停
        tokio::time::sleep(Duration::from_millis(200)).await;
        (client, id)
    });
    drop(rig.server.take());
    rig.rt.block_on(async {
        let (client, id) = &mut client;
        let reply = client.receive().await.unwrap();
        assert_eq!(
            (&reply["id"], &reply["result"]),
            (&json!(id), &json!({ "quitting": true }))
        );
        assert_eq!(client.receive().await, None);
    });
}

#[test]
fn a_task_is_pasted_chosen_and_downloaded() {
    const MASTER: &str = "#EXTM3U\n\
        #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nindex.m3u8?low\n\
        #EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720\nindex.m3u8\n";
    const PLAYLIST: &str =
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXT-X-ENDLIST\n";
    let segment = std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/ts_a/seg0.ts"),
    )
    .unwrap();
    let rig = Rig::new();
    rig.rt.block_on(async {
        let playlist = |text: &'static str| {
            axum::routing::get(move || async move {
                ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], text).into_response()
            })
        };
        let router = axum::Router::new()
            .route("/master.m3u8", playlist(MASTER))
            .route("/index.m3u8", playlist(PLAYLIST))
            .route("/seg0.ts", axum::routing::get(async move || segment));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });

        let mut client = rig.client().await;
        let pasted = client
            .call(
                "tasks.paste",
                json!({ "text": format!("http://{address}/master.m3u8\n不是链接") }),
            )
            .await
            .unwrap();
        let id = pasted["lines"][0]["id"].as_i64().unwrap();
        assert_eq!(pasted["lines"][1]["error"]["message"], "invalid-input");
        assert_eq!(pasted["lines"][1]["error"]["data"]["parameters"]["reason"], "unsupported-link");
        let asked = client
            .until(|method, params| method == "task.stage" && params["stage"]["kind"] == "asking")
            .await;
        assert_eq!(
            asked["stage"]["offer"]["hls"]["variants"][0]["resolution"],
            json!([640, 360])
        );
        let choose = |variant: usize| {
            json!({ "id": id, "answer": { "kind": "hls", "variant": variant, "output": "hls" } })
        };
        assert_eq!(
            client.call("tasks.choose", choose(2)).await,
            Err("invalid-params".to_owned())
        );
        client.call("tasks.choose", choose(0)).await.unwrap();
        client
            .until(|method, params| method == "task.ended" && params["status"]["kind"] == "done")
            .await;
        let got = client.call("tasks.get", json!({ "id": id })).await.unwrap();
        let output = PathBuf::from(got["task"]["outputs"][0].as_str().unwrap());
        assert!(output.starts_with(rig.dir.join("downloads")) && output.is_dir());
        assert_eq!(got["task"]["actions"], json!(["forget", "delete-files"]));

        let forget = json!({ "id": id, "action": "forget" });
        client.call("tasks.act", forget.clone()).await.unwrap();
        client.until(|method, _| method == "task.removed").await;
        assert_eq!(
            client.call("tasks.act", forget).await,
            Err("not-found".to_owned())
        );
    });
}

/// 代理返回 403 时不会在用户确认前请求源站，直连只影响选中的任务。
#[test]
fn a_blocked_task_can_retry_directly_without_switching_other_tasks() {
    let rig = Rig::new();
    rig.rt.block_on(async {
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_url = format!("http://{}/data.zip", origin.local_addr().unwrap());
        let proxy_url = format!("http://{}/", proxy.local_addr().unwrap());
        let requests = Arc::new(AtomicU32::new(0));
        let hits = requests.clone();
        let files = axum::Router::new().route(
            "/data.zip",
            axum::routing::get(move || async move {
                hits.fetch_add(1, Ordering::SeqCst);
                ([(header::CONTENT_TYPE, "application/zip")], "PK-content")
            }),
        );
        let blocked = axum::Router::new().fallback(async || axum::http::StatusCode::FORBIDDEN);
        tokio::spawn(async move { axum::serve(proxy, blocked).await });
        tokio::spawn(async move { axum::serve(origin, files).await });
        let mut client = rig.client().await;
        client
            .call("settings.set", json!({"proxy":proxy_url}))
            .await
            .unwrap();
        let pasted = client
            .call("tasks.paste", json!({"text":origin_url}))
            .await
            .unwrap();
        let id = pasted["lines"][0]["id"].as_i64().unwrap();
        let blocked = client.until(|method, _| method == "task.ended").await;
        assert_eq!(blocked["status"]["reason"], "status:403");
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        client
            .call(
                "tasks.setProxy",
                json!({"id":id,"proxy":"ftp://invalid.example"}),
            )
            .await
            .unwrap_err();
        let original = client.call("tasks.get", json!({"id":id})).await.unwrap();
        assert_eq!(original["task"]["proxy"], "inherit");
        client
            .call("tasks.setProxy", json!({"id":id,"proxy":"direct"}))
            .await
            .unwrap();
        client
            .call("tasks.act", json!({"id":id,"action":"resume"}))
            .await
            .unwrap();
        let ended = client.until(|method, _| method == "task.ended").await;
        assert_eq!(ended["status"]["kind"], "done", "{ended}");
        let done = client.call("tasks.get", json!({"id":id})).await.unwrap();
        assert_eq!(done["task"]["proxy"], "direct");
        assert_eq!(
            std::fs::read(done["task"]["outputs"][0].as_str().unwrap()).unwrap(),
            b"PK-content"
        );
        assert_eq!(
            client.call("settings.get", json!({})).await.unwrap()["proxy"],
            proxy_url
        );
        let before = requests.load(Ordering::SeqCst);
        client
            .call("tasks.paste", json!({"text":origin_url}))
            .await
            .unwrap();
        let blocked = client.until(|method, _| method == "task.ended").await;
        assert_eq!(blocked["status"]["reason"], "status:403");
        assert_eq!(requests.load(Ordering::SeqCst), before);
    });
}

#[test]
fn settings_change_together_or_not_at_all() {
    let rig = Rig::new();
    rig.rt.block_on(async {
        let mut client = rig.client().await;
        let before = client.call("settings.get", json!({})).await.unwrap();
        assert_eq!(before["language"], "system");
        for wrong in [
            json!({ "theme": "blood-moon", "language": "zh-TW" }),
            json!({ "theme": "blood-moon", "language": null }),
            json!({ "language": "en", "webPages": 9 }),
            json!({ "theme": "blood-moon", "torrentProxy": "socks5://" }),
            json!({ "theme": "blood-moon", "proxy": "不是地址" }),
            json!({ "theme": "blood-moon", "webPages": 9 }),
            json!({ "theme": "blood-moon", "maxHeight": 0 }),
        ] {
            client.call("settings.set", wrong).await.unwrap_err();
        }
        assert_eq!(
            client.call("settings.get", json!({})).await.unwrap(),
            before
        );
        assert_eq!(before["maxHeight"], Value::Null);
        let right =
            json!({ "theme": "blood-moon", "webPages": 1, "language":"zh-Hant", "maxHeight": 720 });
        client.call("settings.set", right).await.unwrap();
        let saved = client.call("settings.get", json!({})).await.unwrap();
        assert_eq!(saved["language"], "zh-Hant");
        assert_eq!(saved["effectiveLanguage"], "zh-Hant");
        assert_eq!(saved["maxHeight"], 720);
        // 一起改只报一次
        let changed = |(method, _): &&(String, Value)| method == "settings.changed";
        assert_eq!(client.notices.iter().filter(changed).count(), 1);
        client
            .call("settings.set", json!({ "maxHeight": null }))
            .await
            .unwrap();
        assert_eq!(
            client.call("settings.get", json!({})).await.unwrap()["maxHeight"],
            Value::Null
        );
    });
}

#[test]
fn quality_limit_and_audio_only_work_over_ws() {
    const MASTER: &str = "#EXTM3U\n\
        #EXT-X-STREAM-INF:BANDWIDTH=3200000,RESOLUTION=1920x1080\nindex.m3u8?hd\n\
        #EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=3840x2160\nindex.m3u8?uhd\n";
    const PLAYLIST: &str =
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXT-X-ENDLIST\n";
    let segment = std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/ts_a/seg0.ts"),
    )
    .unwrap();
    let rig = Rig::new();
    rig.rt.block_on(async {
        let playlist = |text: &'static str| {
            axum::routing::get(move || async move {
                ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], text).into_response()
            })
        };
        let router = axum::Router::new()
            .route("/master.m3u8", playlist(MASTER))
            .route("/index.m3u8", playlist(PLAYLIST))
            .route("/seg0.ts", axum::routing::get(async move || segment));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });

        let mut client = rig.client().await;
        // 设定画质上限 720p 且不开启确认：全部候选高于上限时自动选最低档（1080p）直接完成
        client
            .call("settings.set", json!({ "maxHeight": 720 }))
            .await
            .unwrap();
        let auto_pasted = client
            .call(
                "tasks.paste",
                json!({ "text": format!("http://{address}/master.m3u8") }),
            )
            .await
            .unwrap();
        let auto_id = auto_pasted["lines"][0]["id"].as_i64().unwrap();
        client
            .until(|method, params| {
                method == "task.ended"
                    && params["id"] == auto_id
                    && params["status"]["kind"] == "done"
            })
            .await;

        // 开启开始前确认：停在 quality 且 selectedVariant 指向最接近上限的最低档（0 = 1080p）
        client
            .call("settings.set", json!({ "confirmBeforeStart": true }))
            .await
            .unwrap();
        let pasted = client
            .call(
                "tasks.paste",
                json!({ "text": format!("http://{address}/master.m3u8") }),
            )
            .await
            .unwrap();
        let id = pasted["lines"][0]["id"].as_i64().unwrap();
        let asked = client
            .until(|method, params| {
                method == "task.stage"
                    && params["id"] == id
                    && params["stage"]["kind"] == "asking"
            })
            .await;
        assert_eq!(asked["stage"]["offer"]["kind"], "quality");
        assert_eq!(asked["stage"]["offer"]["hls"]["selectedVariant"], 0);

        // 只要音频禁止搭配本地 HLS 输出
        assert_eq!(
            client
                .call(
                    "tasks.choose",
                    json!({ "id": id, "answer": { "kind": "hls", "output": "hls", "audioOnly": true } })
                )
                .await,
            Err("invalid-input".to_owned())
        );
        // 非法名称不消耗确认，省略 output 默认 mp4，配合 audioOnly 输出 .m4a
        assert_eq!(
            client.call("tasks.choose", json!({
                "id": id, "answer": { "kind": "hls", "name": "../audio" }
            })).await,
            Err("invalid-input".to_owned())
        );
        client
            .call(
                "tasks.choose",
                json!({ "id": id, "answer": { "kind": "hls", "audioOnly": true, "name": "采访.M4A" } }),
            )
            .await
            .unwrap();
        client
            .until(|method, params| {
                method == "task.ended"
                    && params["id"] == id
                    && params["status"]["kind"] == "done"
            })
            .await;
        let got = client.call("tasks.get", json!({ "id": id })).await.unwrap();
        assert_eq!(got["task"]["audioOnly"], true);
        let output = PathBuf::from(got["task"]["outputs"][0].as_str().unwrap());
        assert_eq!(output.file_name().and_then(|e| e.to_str()), Some("采访.m4a"));
        assert!(output.is_file());
    });
}

async fn install_local_plugin(client: &mut Client, id: &str, dir: &std::path::Path) -> Value {
    // 首次安装要解包运行时，单次 hello 自检就允许 60 秒。总等待时间与服务层等待插件更新一致。
    const INSTALL_TIMEOUT: Duration = Duration::from_secs(5 * 60);
    let mut last_state = Value::Null;
    tokio::time::timeout(INSTALL_TIMEOUT, async {
        client
            .call(
                "plugins.install",
                json!({ "id": id, "from": { "kind": "local", "dir": dir } }),
            )
            .await
            .unwrap();
        loop {
            client
                .until(|method, params| method == "plugin.changed" && params["id"] == id)
                .await;
            let listed = client.call("plugins.list", json!({})).await.unwrap();
            let plugin = listed["plugins"]
                .as_array()
                .unwrap()
                .iter()
                .find(|plugin| plugin["id"] == id)
                .unwrap_or_else(|| panic!("列表中缺少安装中的插件 {id}"));
            last_state = plugin["state"].clone();
            match last_state["kind"].as_str() {
                Some("ready") => return plugin.clone(),
                Some("installing" | "updating") => {}
                _ => panic!("插件 {id} 安装失败：{last_state}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("等待插件 {id} 安装超时，最后状态：{last_state}"))
}

#[test]
fn plugins_are_inspected_installed_configured_and_uninstalled_over_ws() {
    let dir = std::env::temp_dir().join(format!("solen-control-plugins-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();

    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let dist = workspace.join("third_party/runtime/dist");
    let env_text = std::fs::read_to_string(dist.join("bundle.env")).unwrap();
    let get = |key: &str| {
        env_text
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{key}=")))
            .unwrap()
            .to_owned()
    };
    let qjs = get("QUICKJS_FILE");
    let bundle = solen_app::plugin::Bundle {
        python: solen_app::plugin::Bundled {
            id: get("PYTHON_ID"),
            bytes: std::fs::read(dist.join("python.tar.zst")).unwrap().into(),
            executable: get("PYTHON_EXECUTABLE"),
        },
        quickjs: solen_app::plugin::Bundled {
            id: get("QUICKJS_ID"),
            bytes: std::fs::read(dist.join(&qjs)).unwrap().into(),
            executable: qjs,
        },
    };

    let (service, _events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        solen_app::TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        solen_app::PluginConfig {
            update_every: None,
            ..solen_app::PluginConfig::official(dir.join("plugins"), Some(bundle))
        },
    )
    .unwrap();
    service.set_proxy(&hs_m3u8_core::Proxy::Direct).unwrap();
    let token = new_token().unwrap();
    let options = Options {
        port: 0,
        token: token.clone(),
        folder: dir.join("downloads"),
        file: dir.join("control.json"),
    };
    let server =
        Server::start(solen_app::Handle::clone(&service), Arc::new(Busy), options).unwrap();
    let rt = Runtime::new().unwrap();
    let example_dir = workspace.join("plugins/example");

    rt.block_on(async {
        let mut client = Client::connect(&format!("ws://127.0.0.1:{}/v1", server.port())).await;
        client
            .call("auth", json!({ "token": token }))
            .await
            .unwrap();

        let initial = client.call("plugins.list", json!({})).await.unwrap();
        assert_eq!(initial, json!({ "plugins": [], "sites": [] }));

        let inspected = client
            .call(
                "plugins.inspect",
                json!({ "kind": "local", "dir": example_dir }),
            )
            .await
            .unwrap();
        assert_eq!(inspected["id"], "example");
        assert_eq!(inspected["name_i18n"]["en"], "Example site");
        assert_eq!(
            inspected["isolation"]["isolated"],
            solen_app::plugin::sandbox_support_for_path(&dir).is_supported()
        );

        let example = install_local_plugin(&mut client, "example", &example_dir).await;
        assert_eq!(example["enabled"], true);

        let opts = client
            .call("plugins.options", json!({ "id": "example", "key": "line" }))
            .await
            .unwrap();
        assert_eq!(opts["options"][0]["label_i18n"]["zh-Hant"], "主線路");
        assert_eq!(opts["options"][0]["value"], "main");

        client
            .call(
                "plugins.setSetting",
                json!({ "id": "example", "key": "line", "value": "backup" }),
            )
            .await
            .unwrap();
        client
            .call(
                "plugins.setEnabled",
                json!({ "id": "example", "enabled": false }),
            )
            .await
            .unwrap();
        let after_disable = client.call("plugins.list", json!({})).await.unwrap();
        assert_eq!(after_disable["plugins"][0]["enabled"], false);
        let line = &after_disable["plugins"][0]["settings"][0];
        assert_eq!(line["title_i18n"]["en"], "Download route");
        assert_eq!(line["value"], "backup");

        client
            .call("plugins.uninstall", json!({ "id": "example" }))
            .await
            .unwrap();
        loop {
            let listed = client.call("plugins.list", json!({})).await.unwrap();
            if listed["plugins"].as_array().unwrap().is_empty() {
                break;
            }
            client
                .until(|method, params| method == "plugin.changed" && params["id"] == "example")
                .await;
        }
    });

    drop(server);
    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn plugin_repos_and_indexes_over_ws() {
    let dir = std::env::temp_dir().join(format!("solen-control-repos-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();

    let rt = Runtime::new().unwrap();
    let base = rt.block_on(async {
        let official_index = json!({
            "version": 1,
            "repository": "solen-app/plugins",
            "generated_at": 1_796_621_898,
            "plugins": [{
                "id": "off-one",
                "name": "Official One",
                "ops": ["resolve"],
                "runtimes": ["python"],
                "default_channel": "stable",
                "claims": [{ "hosts": ["off.test"] }],
                "channels": {
                    "stable": {
                        "version": "1.0.0",
                        "commit": "1111111111111111",
                        "url": "https://github.com/solen-app/plugins/releases/download/x/off.zip",
                        "size": 10,
                        "sha256": "a".repeat(64),
                        "updated_at": 1_796_621_898
                    }
                }
            }]
        })
        .to_string();
        let third_index = json!({
            "version": 1,
            "repository": "third-org/plugins",
            "generated_at": 1_796_621_899,
            "plugins": [{
                "id": "third-one",
                "name": "Third One",
                "ops": ["resolve"],
                "runtimes": ["python"],
                "default_channel": "stable",
                "claims": [{ "hosts": ["third.test"] }],
                "channels": {
                    "stable": {
                        "version": "2.0.0",
                        "commit": "2222222222222222",
                        "url": "https://github.com/third-org/plugins/releases/download/x/third.zip",
                        "size": 10,
                        "sha256": "b".repeat(64),
                        "updated_at": 1_796_621_899
                    }
                }
            }]
        })
        .to_string();
        let app = axum::Router::new()
            .route(
                "/index.json",
                axum::routing::get(move || {
                    let body = official_index.clone();
                    async move { body }
                }),
            )
            .route(
                "/repos/third-org/plugins/index.json",
                axum::routing::get(move || {
                    let body = third_index.clone();
                    async move { body }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    });

    let (service, _events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        solen_app::TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        solen_app::PluginConfig {
            root: dir.join("plugins"),
            bundle: None,
            repository: "solen-app/plugins".to_owned(),
            index: hs_m3u8_core::Url::parse(&format!("{base}/index.json")).unwrap(),
            repo_index_base: Some(hs_m3u8_core::Url::parse(&format!("{base}/repos/")).unwrap()),
            official_mirror: None,
            index_timeouts: solen_app::PluginConfig::DEFAULT_INDEX_TIMEOUTS,
            package_timeouts: None,
            github: solen_app::GitHub {
                api: hs_m3u8_core::Url::parse("http://127.0.0.1:9/").unwrap(),
                archive: hs_m3u8_core::Url::parse("http://127.0.0.1:9/").unwrap(),
            },
            legacy: None,
            update_every: None,
            host_compat: solen_app::plugin::HostCompat::current(),
        },
    )
    .unwrap();
    service.set_proxy(&hs_m3u8_core::Proxy::Direct).unwrap();
    let token = new_token().unwrap();
    let options = Options {
        port: 0,
        token: token.clone(),
        folder: dir.join("downloads"),
        file: dir.join("control.json"),
    };
    let server =
        Server::start(solen_app::Handle::clone(&service), Arc::new(Busy), options).unwrap();

    rt.block_on(async {
        let mut client = Client::connect(&format!("ws://127.0.0.1:{}/v1", server.port())).await;
        client
            .call("auth", json!({ "token": token }))
            .await
            .unwrap();

        let initial = client.call("plugins.repos", json!({})).await.unwrap();
        assert_eq!(initial["repos"].as_array().unwrap().len(), 1);
        assert_eq!(initial["repos"][0]["repository"], "solen-app/plugins");
        assert_eq!(initial["repos"][0]["builtin"], true);

        let added = client
            .call(
                "plugins.addRepo",
                json!({ "repository": "https://github.com/third-org/plugins.git" }),
            )
            .await
            .unwrap();
        assert_eq!(added["repo"]["repository"], "third-org/plugins");
        assert_eq!(added["repo"]["builtin"], false);
        assert_eq!(added["index"]["plugins"][0]["id"], "third-one");
        // 控制协议 v1 向后兼容：`channels.stable` 保持选中兼容版对象，`channelReleases.stable` 为候选数组
        assert_eq!(
            added["index"]["plugins"][0]["channels"]["stable"]["version"],
            "2.0.0"
        );
        assert_eq!(
            added["index"]["plugins"][0]["channels"]["stable"]["compatible"],
            true
        );
        assert_eq!(
            added["index"]["plugins"][0]["channelReleases"]["stable"][0]["version"],
            "2.0.0"
        );
        client
            .until(|method, _| method == "plugin.reposChanged")
            .await;

        let indexes = client
            .call("plugins.indexes", json!({ "refresh": true }))
            .await
            .unwrap();
        assert_eq!(indexes["repos"].as_array().unwrap().len(), 2);
        assert_eq!(
            indexes["repos"][1]["index"]["plugins"][0]["id"],
            "third-one"
        );

        let single = client
            .call(
                "plugins.index",
                json!({ "repository": "third-org/plugins", "refresh": false }),
            )
            .await
            .unwrap();
        assert_eq!(single["repository"], "third-org/plugins");

        assert_eq!(
            client
                .call(
                    "plugins.removeRepo",
                    json!({ "repository": "solen-app/plugins" }),
                )
                .await,
            Err("invalid-input".to_owned())
        );

        client
            .call(
                "plugins.removeRepo",
                json!({ "repository": "third-org/plugins" }),
            )
            .await
            .unwrap();
        client
            .until(|method, _| method == "plugin.reposChanged")
            .await;
        let after = client.call("plugins.repos", json!({})).await.unwrap();
        assert_eq!(after["repos"].as_array().unwrap().len(), 1);
    });

    drop(server);
    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stream_offer_exposes_direct_video_and_accepts_selection() {
    use std::future::Future;
    use std::pin::Pin;

    use solen_app::page::{Cookie, Stream};
    use solen_app::{Page, PageEvent, PageHost, PagePace, PageSession, Verdict};
    use tokio::sync::mpsc;

    const PLAYLIST: &str =
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXT-X-ENDLIST\n";
    let video_len = 64 * 1024usize;
    let video_body = vec![0x55u8; video_len];

    struct StubPage {
        _tx: mpsc::UnboundedSender<PageEvent>,
    }
    impl Page for StubPage {
        fn cookies(
            &self,
            _: &hs_m3u8_core::Url,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<Cookie>, String>> + Send>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    struct StubHost {
        base: hs_m3u8_core::Url,
    }
    impl PageHost for StubHost {
        fn open(
            &self,
            _: TaskId,
            _: &hs_m3u8_core::Url,
            _: &hs_m3u8_core::Proxy,
        ) -> Option<PageSession> {
            let (tx, rx) = mpsc::unbounded_channel();
            let top = self.base.join("watch").unwrap();
            let _ = tx.send(PageEvent::Navigated);
            let _ = tx.send(PageEvent::Verdict(Verdict::Page));
            let _ = tx.send(PageEvent::Title("直链测试视频".to_owned()));
            let _ = tx.send(PageEvent::Stream(Box::new(Stream {
                url: self.base.join("index.m3u8").unwrap(),
                frame: Some(top.clone()),
                top: Some(top.clone()),
                agent: "FakeBrowser/1".to_owned(),
                label: None,
            })));
            let _ = tx.send(PageEvent::Stream(Box::new(Stream {
                url: self.base.join("movie.mp4").unwrap(),
                frame: Some(top.clone()),
                top: Some(top.clone()),
                agent: "FakeBrowser/1".to_owned(),
                label: Some("1080p".to_owned()),
            })));
            let _ = tx.send(PageEvent::Stream(Box::new(Stream {
                url: self.base.join("poster.png").unwrap(),
                frame: Some(top.clone()),
                top: Some(top),
                agent: "FakeBrowser/1".to_owned(),
                label: None,
            })));
            Some(PageSession {
                events: rx,
                page: Box::new(StubPage { _tx: tx }),
            })
        }
    }

    let rig = Rig::new();
    rig.rt.block_on(async {
        let router = axum::Router::new()
            .route(
                "/watch",
                axum::routing::get(|| async {
                    ([(header::CONTENT_TYPE, "text/html")], "<html></html>").into_response()
                }),
            )
            .route(
                "/index.m3u8",
                axum::routing::get(|| async {
                    (
                        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        PLAYLIST,
                    )
                        .into_response()
                }),
            )
            .route(
                "/movie.mp4",
                axum::routing::get(move || {
                    let body = video_body.clone();
                    async move { ([(header::CONTENT_TYPE, "video/mp4")], body).into_response() }
                }),
            )
            .route(
                "/poster.png",
                axum::routing::get(|| async {
                    ([(header::CONTENT_TYPE, "image/png")], vec![0x89u8; 32]).into_response()
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let base = hs_m3u8_core::Url::parse(&format!("http://{addr}/")).unwrap();
        rig.service.set_page_host(
            Arc::new(StubHost { base: base.clone() }),
            PagePace {
                decide_within: Duration::from_secs(10),
                adopt_after: Duration::from_millis(120),
                play_after: Duration::from_millis(400),
            },
        );

        let mut client = rig.client().await;
        let pasted = client
            .call(
                "tasks.paste",
                json!({ "text": format!("http://{addr}/watch") }),
            )
            .await
            .unwrap();
        let id = pasted["lines"][0]["id"].as_i64().unwrap();
        let asked = client
            .until(|method, params| {
                method == "task.stage"
                    && params["id"] == id
                    && params["stage"]["kind"] == "asking"
                    && params["stage"]["offer"]["kind"] == "streams"
            })
            .await;
        let streams = asked["stage"]["offer"]["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 3);
        assert_eq!(streams[0]["kind"], "hls");
        assert!(streams[0]["hls"].is_object());
        assert!(streams[0]["file"].is_null());
        assert_eq!(streams[1]["kind"], "file");
        assert_eq!(streams[1]["label"], "1080p");
        assert!(streams[1]["hls"].is_null());
        assert_eq!(streams[1]["file"]["length"], video_len);
        assert_eq!(streams[1]["file"]["contentType"], "video/mp4");
        assert!(streams[2]["kind"].is_null());
        assert!(streams[2]["reason"].is_string());

        client
            .call(
                "tasks.choose",
                json!({ "id": id, "answer": { "kind": "stream", "index": 1 } }),
            )
            .await
            .unwrap();
        client
            .until(|method, params| {
                method == "task.ended" && params["id"] == id && params["status"]["kind"] == "done"
            })
            .await;
        let got = client.call("tasks.get", json!({ "id": id })).await.unwrap();
        assert_eq!(got["task"]["kind"], "file");
        assert_eq!(got["task"]["title"], "直链测试视频.mp4");
        let output = PathBuf::from(got["task"]["outputs"][0].as_str().unwrap());
        assert_eq!(std::fs::metadata(&output).unwrap().len(), video_len as u64);
    });
}

#[test]
fn batches_preview_preferences_and_retry_work_over_ws() {
    let rig = Rig::new();
    rig.rt.block_on(async {
        let router = axum::Router::new()
            .route(
                "/one.bin",
                axum::routing::get(|| async {
                    (
                        [
                            (header::CONTENT_TYPE, "application/octet-stream"),
                            (header::CONTENT_LENGTH, "8"),
                        ],
                        b"12345678".to_vec(),
                    )
                        .into_response()
                }),
            )
            .route(
                "/two.bin",
                axum::routing::get(|headers: axum::http::HeaderMap| async move {
                    if headers.get("x-key").and_then(|v| v.to_str().ok()) != Some("ok") {
                        return axum::http::StatusCode::FORBIDDEN.into_response();
                    }
                    (
                        [
                            (header::CONTENT_TYPE, "application/octet-stream"),
                            (header::CONTENT_LENGTH, "8"),
                        ],
                        b"abcdefgh".to_vec(),
                    )
                        .into_response()
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let mut client = rig.client().await;

        let mixed = format!("http://{addr}/one.bin\n无效行\ncurl 'http://{addr}/two.bin' \\\n -H 'Cookie: demo=sample-secret'");
        let input = rig.dir.join("links.txt");
        std::fs::write(&input, &mixed).unwrap();
        let folder = rig.dir.join("downloads");
        for (method, params) in [
            (
                "batches.paste",
                json!({"text":mixed,"previewMixed":true,"folder":folder}),
            ),
            (
                "batches.importPaths",
                json!({"paths":[input],"previewMixed":true,"folder":folder}),
            ),
        ] {
            let preview = client.call(method, params).await.unwrap();
            assert_eq!(preview["kind"], "batch");
            let batch = &preview["batch"];
            assert_eq!(batch["phase"], "previewing");
            assert_eq!(batch["preferences"]["autoCategorize"], false);
            assert_eq!(batch["items"][1]["canCheck"], false);
            assert_eq!(batch["items"][3]["rawText"], "#4");
            assert!(!preview.to_string().contains("sample-secret"));
            assert_eq!(
                client.call("tasks.list", json!({})).await.unwrap()["tasks"],
                json!([])
            );
            client
                .call("batches.act", json!({"id":batch["id"],"action":"discard"}))
                .await
                .unwrap();
        }

        // 省略 previewMixed 的既有客户端仍逐行取得成功与拒收结果。
        let single = client
            .call("batches.paste", json!({ "text": mixed }))
            .await
            .unwrap();
        assert_eq!(single["kind"], "single");
        assert_eq!(single["lines"][1]["error"]["message"], "invalid-input");
        assert!(!single.to_string().contains("sample-secret"));
        let first_id = single["lines"][0]["id"].as_i64().unwrap();
        client
            .until(|method, params| {
                method == "task.ended"
                    && params["id"] == first_id
                    && params["status"]["kind"] == "done"
            })
            .await;

        // 2 条及以上有效链接进入批量预览（其中 /one.bin 已在列表中，/two.bin 返回 403 需要处理，再加一条带 query 的新链接）
        let text = format!(
            "http://{addr}/one.bin\nhttp://{addr}/one.bin?v=2\nhttp://{addr}/two.bin\n无效行"
        );
        let created = client
            .call(
                "batches.paste",
                json!({ "text": text, "title": "协议批次测试" }),
            )
            .await
            .unwrap();
        assert_eq!(created["kind"], "batch");
        let batch_id = created["batch"]["id"].as_i64().unwrap();
        assert_eq!(created["batch"]["phase"], "previewing");
        assert_eq!(created["batch"]["source"]["kind"], "paste");

        // 等待后台探测收敛
        let probed_batch = loop {
            let got = client
                .call("batches.get", json!({ "id": batch_id }))
                .await
                .unwrap();
            let items = got["batch"]["items"].as_array().unwrap();
            let all_probed = items
                .iter()
                .all(|item| item["probeState"]["state"].as_str().unwrap() != "probing");
            if all_probed {
                break got["batch"].clone();
            }
            client
                .until(|method, params| {
                    method == "batch.changed" && params["batch"]["id"] == batch_id
                })
                .await;
        };

        // 校验 wire 字段名均为 camelCase、枚举取值均为 kebab-case
        let probed_items = probed_batch["items"].as_array().unwrap();
        let existing_item = probed_items
            .iter()
            .find(|i| i["rawText"].as_str().unwrap().ends_with("/one.bin"))
            .unwrap();
        assert_eq!(existing_item["mediaKind"], "file");
        assert_eq!(existing_item["probeState"]["state"], "ready");
        assert_eq!(existing_item["duplicate"]["kind"], "existing-task");
        assert_eq!(existing_item["duplicate"]["torrentLocked"], false);
        assert!(existing_item["duplicate"]["taskId"].as_i64().is_some());
        assert_eq!(existing_item["meta"]["exactSize"], true);
        assert_eq!(existing_item["overrides"]["maxHeight"], "inherit");

        let auth_item = probed_items
            .iter()
            .find(|i| i["rawText"].as_str().unwrap().ends_with("/two.bin"))
            .unwrap();
        assert_eq!(auth_item["probeState"]["state"], "needs-attention");
        assert_eq!(
            auth_item["probeState"]["attention"]["kind"],
            "auth-or-challenge"
        );
        assert_eq!(auth_item["probeState"]["attention"]["status"], 403);

        let bad_item = probed_items
            .iter()
            .find(|i| i["rawText"] == "#4")
            .unwrap();
        assert_eq!(bad_item["probeState"]["state"], "unusable");
        assert_eq!(bad_item["probeState"]["reason"]["kind"], "invalid-link");

        // 校验单条覆盖的三态 maxHeight 与 camelCase customName 往返
        let fresh_item_id = probed_items
            .iter()
            .find(|i| i["rawText"].as_str().unwrap().ends_with("/one.bin?v=2"))
            .unwrap()["id"]
            .as_i64()
            .unwrap();
        let overridden = client
            .call(
                "batches.setItemOverride",
                json!({
                    "id": batch_id,
                    "itemId": fresh_item_id,
                    "maxHeight": null,
                    "customName": "自定义名",
                }),
            )
            .await
            .unwrap();
        let ov_item = overridden["batch"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == fresh_item_id)
            .unwrap();
        assert!(ov_item["overrides"]["maxHeight"].is_null());
        assert_eq!(ov_item["overrides"]["customName"], "自定义名");

        let reset_ov = client
            .call(
                "batches.setItemOverride",
                json!({
                    "id": batch_id,
                    "itemId": fresh_item_id,
                    "maxHeight": "inherit",
                    "customName": null,
                }),
            )
            .await
            .unwrap();
        let reset_item = reset_ov["batch"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == fresh_item_id)
            .unwrap();
        assert_eq!(reset_item["overrides"]["maxHeight"], "inherit");
        assert!(reset_item["overrides"]["customName"].is_null());

        // 中 3 回归：查询不存在的批次应返回标准错误码 4 ("not-found") 且 parameters 携带 batch 编号
        let req_id = client.send("batches.get", json!({ "id": 999_999 })).await;
        let missing_resp = loop {
            let msg = client.receive().await.unwrap();
            if msg["id"] == req_id {
                break msg;
            }
        };
        assert_eq!(missing_resp["error"]["code"], 4);
        assert_eq!(missing_resp["error"]["message"], "not-found");
        assert_eq!(
            missing_resp["error"]["data"]["parameters"]["batch"],
            999_999
        );

        // 高 4 回归：在 settings.folder 保持默认未改写时，
        // 1) 省略 folder 调用 batches.paste 应记录 autoCategorize = true（即使此刻全局 categorize = false 亦不静态清零）；
        // 2) 开启全局 categorize = true 后显式传入自定义 folder 调用 batches.paste，应记录 autoCategorize = false。
        client
            .call("settings.set", json!({ "categorize": false }))
            .await
            .unwrap();
        let default_dir_batch = client
            .call(
                "batches.paste",
                json!({
                    "text": format!("http://{addr}/one.bin\nhttp://{addr}/two.bin"),
                    "title": "默认目录批次",
                }),
            )
            .await
            .unwrap();
        let def_bid = default_dir_batch["batch"]["id"].as_i64().unwrap();
        assert_eq!(
            default_dir_batch["batch"]["preferences"]["autoCategorize"],
            true
        );
        client
            .call("batches.act", json!({ "id": def_bid, "action": "discard" }))
            .await
            .unwrap();

        client
            .call("settings.set", json!({ "categorize": true }))
            .await
            .unwrap();
        let custom_dir = rig.dir.join("explicit-custom-out");
        std::fs::create_dir_all(&custom_dir).unwrap();
        let explicit_dir_batch = client
            .call(
                "batches.paste",
                json!({
                    "text": format!("http://{addr}/one.bin\nhttp://{addr}/two.bin"),
                    "title": "显式目录批次",
                    "folder": custom_dir,
                }),
            )
            .await
            .unwrap();
        let exp_bid = explicit_dir_batch["batch"]["id"].as_i64().unwrap();
        assert_eq!(
            explicit_dir_batch["batch"]["preferences"]["autoCategorize"],
            false
        );
        client
            .call("batches.act", json!({ "id": exp_bid, "action": "discard" }))
            .await
            .unwrap();
        client
            .call("settings.set", json!({ "categorize": false }))
            .await
            .unwrap();

        let updated = client
            .call(
                "batches.setPreferences",
                json!({
                    "id": batch_id,
                    "namingTemplate": "{序号} {标题}",
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            updated["batch"]["preferences"]["namingTemplate"],
            "{序号} {标题}"
        );

        let started = client
            .call("batches.start", json!({ "id": batch_id }))
            .await
            .unwrap();
        assert_eq!(started["batch"]["phase"], "active");

        // 等待新文件完成、two.bin 因 403 失败
        loop {
            let listed = client.call("tasks.list", json!({})).await.unwrap();
            let batch_tasks: Vec<&Value> = listed["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|t| t["batchId"] == batch_id)
                .collect();
            let done = batch_tasks
                .iter()
                .filter(|t| t["status"]["kind"] == "done")
                .count();
            let failed = batch_tasks
                .iter()
                .filter(|t| t["status"]["kind"] == "failed")
                .count();
            if done == 1 && failed == 1 {
                break;
            }
            let _ = client.receive().await.unwrap();
        }

        // 批量粘贴同源 cURL 修复 403 项
        let fixed = client
            .call(
                "batches.act",
                json!({
                    "id": batch_id,
                    "action": "apply-curl",
                    "curl": format!("curl 'http://{addr}/two.bin' -H 'X-Key: ok'")
                }),
            )
            .await
            .unwrap();
        assert_eq!(fixed["count"], 1);

        loop {
            let listed = client.call("tasks.list", json!({})).await.unwrap();
            let all_done = listed["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|t| t["batchId"] == batch_id)
                .all(|t| t["status"]["kind"] == "done");
            if all_done {
                break;
            }
            let _ = client.receive().await.unwrap();
        }
    });
}

#[test]
fn protocol_v2_accounts_and_account_required_confidentiality_over_ws() {
    let dir =
        std::env::temp_dir().join(format!("solen-control-v2-accounts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();

    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let dist = workspace.join("third_party/runtime/dist");
    let env_text = std::fs::read_to_string(dist.join("bundle.env")).unwrap();
    let get = |key: &str| {
        env_text
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{key}=")))
            .unwrap()
            .to_owned()
    };
    let qjs = get("QUICKJS_FILE");
    let bundle = solen_app::plugin::Bundle {
        python: solen_app::plugin::Bundled {
            id: get("PYTHON_ID"),
            bytes: std::fs::read(dist.join("python.tar.zst")).unwrap().into(),
            executable: get("PYTHON_EXECUTABLE"),
        },
        quickjs: solen_app::plugin::Bundled {
            id: get("QUICKJS_ID"),
            bytes: std::fs::read(dist.join(&qjs)).unwrap().into(),
            executable: qjs,
        },
    };

    let rt = Runtime::new().unwrap();
    let media_addr = rt.block_on(async {
        let router = axum::Router::new().route(
            "/a.mp4",
            axum::routing::get(|| async {
                (
                    [(header::CONTENT_TYPE, "video/mp4")],
                    b"ctrl-v2-mp4-data".to_vec(),
                )
                    .into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        addr
    });

    let pdir = dir.join("v2-plugin");
    std::fs::create_dir_all(&pdir).unwrap();
    std::fs::write(
        pdir.join("plugin.json"),
        serde_json::json!({
            "protocol": 2,
            "min_solen_version": "0.7.0",
            "id": "ctrl-v2",
            "name": "控制协议二版样例",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve", "login", "logout", "browse"],
            "runtimes": ["python"],
            "claims": [{ "hosts": ["ctrlv2.test"] }],
            "ui": {
                "version": 1,
                "entries": [{
                    "key": "releases",
                    "op": "browse",
                    "label": "浏览资源",
                    "label_i18n": { "en": "Browse assets" }
                }]
            },
            "session": { "mode": "multiplex", "scope": "account" }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        pdir.join("main.py"),
        format!(
            r#"from pathlib import Path
from solen_plugin import Plugin, fail
plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))

@plugin.on("resolve")
def on_resolve(_ctx, req):
    acc = req.get("account_id")
    if not acc:
        fail("account_required", "请先登录账号", reason="missing")
    return {{"media": {{"id": "m1", "title": f"Item-{{acc}}", "formats": [
        {{"id": "f1", "url": "http://{media_addr}/a.mp4", "protocol": "http", "ext": "mp4", "video": "avc1", "audio": "mp4a"}}
    ]}}}}

@plugin.on("login")
def on_login(_ctx, req):
    ev = req.get("event")
    if ev == "open":
        return {{"view": {{
            "rev": 1,
            "title": "扫码或填码",
            "blocks": [
                {{"type": "qr", "payload": "https://auth.ctrlv2.test/qr/SECRET_QR_PAYLOAD_DO_NOT_BROADCAST", "expires_in": 60, "poll_ms": 5000}},
                {{"type": "form", "fields": [
                    {{"key": "uid", "type": "text", "label": "账号编号", "value": "", "required": True}},
                    {{"key": "pw", "type": "password", "label": "口令", "required": True}},
                ]}}
            ],
            "actions": [{{"id": "go", "label": "登录", "send": ["uid", "pw"]}}]
        }}}}
    if ev == "poll":
        return {{"pending": True}}
    if ev == "submit":
        vals = req.get("values") or {{}}
        uid = str(vals.get("uid") or "u1")
        return {{"account": {{"id": uid, "name": f"User {{uid}}", "handle": f"@{{uid}}", "detail": "Pro"}}}}
    return {{"cancelled": True}}

@plugin.on("logout")
def on_logout(_ctx, _req):
    return {{}}

@plugin.on("browse")
def on_browse(_ctx, _req):
    return {{"cancelled": True}}

if __name__ == "__main__":
    plugin.run()
"#
        ),
    )
    .unwrap();

    let (service, _events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        solen_app::TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        solen_app::PluginConfig {
            update_every: None,
            ..solen_app::PluginConfig::official(dir.join("plugins"), Some(bundle))
        },
    )
    .unwrap();
    service.set_proxy(&hs_m3u8_core::Proxy::Direct).unwrap();
    let token = new_token().unwrap();
    let options = Options {
        port: 0,
        token: token.clone(),
        folder: dir.join("downloads"),
        file: dir.join("control.json"),
    };
    let server =
        Server::start(solen_app::Handle::clone(&service), Arc::new(Busy), options).unwrap();

    rt.block_on(async {
        let mut client = Client::connect(&format!("ws://127.0.0.1:{}/v1", server.port())).await;
        client
            .call("auth", json!({ "token": token }))
            .await
            .unwrap();

        let plugin = install_local_plugin(&mut client, "ctrl-v2", &pdir).await;
        assert_eq!(plugin["protocol"], 2);
        assert_eq!(plugin["uiEntries"][0]["key"], "releases");
        assert_eq!(plugin["uiEntries"][0]["requires_account"], false);
        assert_eq!(plugin["accounts"], json!([]));

        let pasted = client
            .call(
                "tasks.paste",
                json!({ "text": "https://ctrlv2.test/item/1" }),
            )
            .await
            .unwrap();
        let tid = pasted["lines"][0]["id"].as_i64().unwrap();
        let asked = tokio::time::timeout(
            Duration::from_secs(10),
            client.until(|method, params| {
                method == "task.stage"
                    && params["id"] == tid
                    && params["stage"]["kind"] == "asking"
            }),
        )
        .await
        .expect("等待 account-required stage 超时");
        assert_eq!(asked["stage"]["offer"]["kind"], "account-required");
        assert_eq!(asked["stage"]["offer"]["plugin"], "ctrl-v2");
        assert_eq!(asked["stage"]["offer"]["reason"], "missing");

        // 控制协议严禁接受鉴权提交（tasks.choose 必须拒绝）
        assert!(
            client
                .call(
                    "tasks.choose",
                    json!({ "id": tid, "answer": { "kind": "account-required", "password": "secret" } }),
                )
                .await
                .is_err()
        );

        // 宿主内部跑两次 login 登录 u1 与 u2，检查首个账号登录后任务自动继续完成，且控制协议通知绝不泄露二维码载荷与口令
        for uid in ["u1", "u2"] {
            let mut rx = service.open_plugin_login("ctrl-v2", true).unwrap();
            let flow_id = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match &rx.borrow().phase {
                        solen_app::PluginFlowPhase::Showing { view, .. } => {
                            assert_eq!(view.rev, 1);
                            break rx.borrow().flow_id.clone();
                        }
                        solen_app::PluginFlowPhase::Failed { message, .. } => {
                            panic!("打开登录失败：{message}");
                        }
                        _ => {}
                    }
                    rx.changed().await.unwrap();
                }
            })
            .await
            .expect("等待 open_plugin_login 首屏超时");
            let mut values = std::collections::BTreeMap::new();
            values.insert("uid".to_owned(), serde_json::json!(uid));
            values.insert(
                "pw".to_owned(),
                serde_json::json!("SECRET_PW_DO_NOT_BROADCAST"),
            );
            tokio::time::timeout(
                Duration::from_secs(10),
                service.submit_plugin_login("ctrl-v2", &flow_id, 1, "go", values),
            )
            .await
            .expect("等待 submit_plugin_login 超时")
            .unwrap()
            .unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if matches!(
                        rx.borrow().phase,
                        solen_app::PluginFlowPhase::LoginDone { .. }
                    ) {
                        break;
                    }
                    rx.changed().await.unwrap();
                }
            })
            .await
            .expect("等待 LoginDone 超时");
        }

        let listed = client.call("plugins.list", json!({})).await.unwrap();
        let accounts = listed["plugins"][0]["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 2);

        // 等待 u1 登录后自动唤醒的 tid 下载完成
        tokio::time::timeout(
            Duration::from_secs(10),
            client.until(|method, params| {
                method == "task.ended" && params["id"] == tid && params["status"]["kind"] == "done"
            }),
        )
        .await
        .expect("等待 tid 自动恢复下载完成超时");
        let serialized_notices = serde_json::to_string(&client.notices).unwrap();
        assert!(!serialized_notices.contains("SECRET_QR_PAYLOAD_DO_NOT_BROADCAST"));
        assert!(!serialized_notices.contains("SECRET_PW_DO_NOT_BROADCAST"));
        assert!(!serde_json::to_string(&listed).unwrap().contains("SECRET_"));

        client
            .call(
                "plugins.setDefaultAccount",
                json!({ "id": "ctrl-v2", "accountId": "u1" }),
            )
            .await
            .unwrap();
        let after_def = client.call("plugins.list", json!({})).await.unwrap();
        let u1 = after_def["plugins"][0]["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["accountId"] == "u1")
            .unwrap();
        assert_eq!(u1["isDefault"], true);

        client
            .call(
                "plugins.logout",
                json!({ "id": "ctrl-v2", "accountId": "u1" }),
            )
            .await
            .unwrap();
        let after_logout = client.call("plugins.list", json!({})).await.unwrap();
        let remaining = after_logout["plugins"][0]["accounts"].as_array().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["accountId"], "u2");
        assert_eq!(remaining[0]["isDefault"], true);
    });

    drop(server);
    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn clipboard_monitor_setting_and_expired_source_replacement_rpcs_work_end_to_end() {
    let rig = Rig::new();
    let payload: Vec<u8> = (0..128 * 1024u32)
        .map(|i| (i.wrapping_mul(1_103_515_245) >> 16) as u8)
        .collect();
    let bigger: Vec<u8> = (0..160 * 1024u32)
        .map(|i| (i.wrapping_mul(1_103_515_245) >> 16) as u8)
        .collect();

    rig.rt.block_on(async {
        let mut client = rig.client().await;

        // 1. clipboardMonitor 默认 false，可通过 settings.set 持久化读写
        let initial_settings = client.call("settings.get", json!({})).await.unwrap();
        assert_eq!(initial_settings["clipboardMonitor"], false);
        client
            .call("settings.set", json!({ "clipboardMonitor": true }))
            .await
            .unwrap();
        let updated_settings = client.call("settings.get", json!({})).await.unwrap();
        assert_eq!(updated_settings["clipboardMonitor"], true);
        client
            .call("settings.set", json!({ "clipboardMonitor": false }))
            .await
            .unwrap();
        let reset_settings = client.call("settings.get", json!({})).await.unwrap();
        assert_eq!(reset_settings["clipboardMonitor"], false);

        // 2. 启动带 Range 支持的测试 HTTP 服务：/old.bin 在发完前 72 KiB 后对后续分段请求返回 403 模拟中途签名过期
        let p_old = Arc::new(payload.clone());
        let p_fresh = Arc::new(payload.clone());
        let p_big = Arc::new(bigger.clone());

        let range_reply = |headers: axum::http::HeaderMap, data: &[u8], cap: Option<usize>| {
            let total = data.len();
            if let Some(r) = headers
                .get(header::RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("bytes="))
                && let Some((s, e)) = r.split_once('-')
                && let Ok(start) = s.trim().parse::<usize>()
                && start < total
            {
                if let Some(cutoff) = cap
                    && start >= cutoff
                {
                    return axum::http::StatusCode::FORBIDDEN.into_response();
                }
                let max_end = cap.map_or(total - 1, |c| c.min(total) - 1);
                let end = if e.trim().is_empty() {
                    max_end
                } else {
                    e.trim().parse::<usize>().unwrap_or(max_end).min(max_end)
                };
                let slice = data[start..=end].to_vec();
                return (
                    axum::http::StatusCode::PARTIAL_CONTENT,
                    [
                        (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                        (header::ACCEPT_RANGES, "bytes".to_owned()),
                        (
                            header::CONTENT_RANGE,
                            format!("bytes {start}-{end}/{total}"),
                        ),
                        (header::CONTENT_LENGTH, slice.len().to_string()),
                    ],
                    slice,
                )
                    .into_response();
            }
            (
                axum::http::StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                    (header::ACCEPT_RANGES, "bytes".to_owned()),
                    (header::CONTENT_LENGTH, total.to_string()),
                ],
                data.to_vec(),
            )
                .into_response()
        };

        let router = axum::Router::new()
            .route(
                "/old.bin",
                axum::routing::any(
                    move |method: axum::http::Method, headers: axum::http::HeaderMap| {
                        let data = p_old.clone();
                        async move {
                            if method == axum::http::Method::HEAD {
                                return (
                                    axum::http::StatusCode::OK,
                                    [
                                        (
                                            header::CONTENT_TYPE,
                                            "application/octet-stream".to_owned(),
                                        ),
                                        (header::ACCEPT_RANGES, "bytes".to_owned()),
                                        (header::CONTENT_LENGTH, data.len().to_string()),
                                    ],
                                    Vec::<u8>::new(),
                                )
                                    .into_response();
                            }
                            range_reply(headers, &data, Some(72 * 1024))
                        }
                    },
                ),
            )
            .route(
                "/big.bin",
                axum::routing::any(move |headers: axum::http::HeaderMap| {
                    let d = p_big.clone();
                    async move { range_reply(headers, &d, None) }
                }),
            )
            .route(
                "/fresh.bin",
                axum::routing::any(move |headers: axum::http::HeaderMap| {
                    let d = p_fresh.clone();
                    async move { range_reply(headers, &d, None) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let pasted = client
            .call(
                "tasks.paste",
                json!({ "text": format!("http://{addr}/old.bin") }),
            )
            .await
            .unwrap();
        let id = pasted["lines"][0]["id"].as_i64().unwrap();
        client
            .until(|method, params| {
                method == "task.ended" && params["id"] == id && params["status"]["kind"] == "failed"
            })
            .await;

        let got_expired = client.call("tasks.get", json!({ "id": id })).await.unwrap();
        assert_eq!(got_expired["task"]["expired"], true);

        // 3. 提交异大小新地址 → unconfirmed + dismissUnconfirmed + redownloadUnconfirmed
        let unconfirmed_res = client
            .call(
                "tasks.replaceSource",
                json!({
                    "id": id,
                    "source": { "kind": "paste", "text": format!("http://{addr}/big.bin") }
                }),
            )
            .await
            .unwrap();
        assert_eq!(unconfirmed_res["outcome"], "unconfirmed");
        assert_eq!(
            unconfirmed_res["unconfirmedSource"]["reasons"][0]["code"],
            "size-changed"
        );
        assert_eq!(
            unconfirmed_res["unconfirmedSource"]["suggestedSaveAs"],
            "old 2.bin"
        );

        let snap_with_unconfirmed = client.call("tasks.get", json!({ "id": id })).await.unwrap();
        assert!(snap_with_unconfirmed["task"]["unconfirmedSource"].is_object());

        client
            .call("tasks.dismissUnconfirmed", json!({ "id": id }))
            .await
            .unwrap();
        let snap_dismissed = client.call("tasks.get", json!({ "id": id })).await.unwrap();
        assert!(snap_dismissed["task"]["unconfirmedSource"].is_null());

        // 再次提交异大小并调用 redownloadUnconfirmed 另存重下
        client
            .call(
                "tasks.replaceSource",
                json!({
                    "id": id,
                    "source": { "kind": "paste", "text": format!("http://{addr}/big.bin") }
                }),
            )
            .await
            .unwrap();
        let redown = client
            .call("tasks.redownloadUnconfirmed", json!({ "id": id }))
            .await
            .unwrap();
        let new_id = redown["id"].as_i64().unwrap();
        assert_ne!(new_id, id);
        client
            .until(|method, params| {
                method == "task.ended"
                    && params["id"] == new_id
                    && params["status"]["kind"] == "done"
            })
            .await;

        // 4. 原任务换上一致的新签名地址 → resumed + task.sourceReplaced + 续传完成
        let resumed_res = client
            .call(
                "tasks.replaceSource",
                json!({
                    "id": id,
                    "source": { "kind": "paste", "text": format!("http://{addr}/fresh.bin") }
                }),
            )
            .await
            .unwrap();
        assert_eq!(resumed_res["outcome"], "resumed");
        client
            .until(|method, params| {
                method == "task.ended" && params["id"] == id && params["status"]["kind"] == "done"
            })
            .await;

        let got_done = client.call("tasks.get", json!({ "id": id })).await.unwrap();
        let final_path = PathBuf::from(got_done["task"]["outputs"][0].as_str().unwrap());
        assert_eq!(std::fs::read(&final_path).unwrap(), payload);
    });
}

#[test]
fn diagnostics_export_via_control_protocol_writes_redacted_zip() {
    let rig = Rig::new();
    rig.service.record_diagnostic_log(
        "control-test",
        "Authorization: Bearer CTRL_CANARY_BEARER_99",
    );
    let out_zip = rig.dir.join("exported-diag.zip");

    let result = rig.rt.block_on(async {
        let mut client = rig.client().await;
        client
            .call(
                "diagnostics.export",
                json!({ "path": out_zip.to_string_lossy() }),
            )
            .await
            .unwrap()
    });

    assert_eq!(result["path"], out_zip.to_string_lossy().as_ref());
    assert!(result["bytes"].as_u64().unwrap() > 0);
    assert!(out_zip.is_file());

    let mut archive = zip::ZipArchive::new(std::fs::File::open(&out_zip).unwrap()).unwrap();
    let mut found_app_log = false;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).unwrap();
        let name = entry.name().unwrap().into_owned();
        let mut content = String::new();
        std::io::Read::read_to_string(&mut entry, &mut content).unwrap();
        assert!(
            !content.contains("CTRL_CANARY_BEARER_99"),
            "entry {name} leaked bearer canary"
        );
        if name == "logs/app.log" {
            found_app_log = true;
            assert!(content.contains("<redacted>"), "{content}");
        }
    }
    assert!(found_app_log);
}

#[test]
fn hls_mkv_subtitle_and_delete_files_over_control_protocol() {
    let rig = Rig::new();
    let seg = std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/ts_a/seg0.ts"),
    )
    .unwrap();
    let base = rig.rt.block_on(async move {
        let router = axum::Router::new()
            .route(
                "/video.m3u8",
                axum::routing::get(|| async {
                    (
                        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2.0,\nseg0.ts\n#EXT-X-ENDLIST\n",
                    )
                }),
            )
            .route(
                "/seg0.ts",
                axum::routing::get(move || {
                    let seg = seg.clone();
                    async move { ([(header::CONTENT_TYPE, "video/mp2t")], seg).into_response() }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{addr}/")
    });

    rig.rt.block_on(async {
        let mut client = rig.client().await;
        client
            .call("settings.set", json!({ "confirmBeforeStart": true }))
            .await
            .unwrap();
        let added = client
            .call(
                "tasks.paste",
                json!({
                    "text": format!("{base}video.m3u8"),
                    "folder": rig.dir.join("out").to_string_lossy(),
                }),
            )
            .await
            .unwrap();
        let id = added["lines"][0]["id"].as_i64().unwrap();
        client
            .until(|method, params| {
                method == "task.stage" && params["id"] == id && params["stage"]["kind"] == "asking"
            })
            .await;
        client
            .call(
                "tasks.choose",
                json!({
                    "id": id,
                    "answer": {
                        "kind": "hls",
                        "output": "mkv",
                        "subtitleDelivery": "embed"
                    }
                }),
            )
            .await
            .unwrap();
        client
            .until(|method, params| {
                method == "task.ended" && params["id"] == id && params["status"]["kind"] == "done"
            })
            .await;

        let got = client.call("tasks.get", json!({ "id": id })).await.unwrap();
        let mkv = PathBuf::from(got["task"]["outputs"][0].as_str().unwrap());
        assert!(mkv.is_file());
        assert_eq!(got["task"]["result"]["media"]["container"], "MKV");
        assert!(
            got["task"]["actions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str() == Some("delete-files"))
        );

        client
            .call("tasks.act", json!({ "id": id, "action": "delete-files" }))
            .await
            .unwrap();
        assert!(!mkv.exists(), "delete-files 应连同 MKV 主文件一起删除");
    });
}
