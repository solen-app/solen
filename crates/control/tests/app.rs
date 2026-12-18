//! 发版前的验收（make acceptance_app）：在空的主目录下起打包好的应用，经控制协议对真实网站走一遍，要联网；期间会打开应用
//! 的窗口。`SOLEN_APP` 为应用的程序文件。只在 macOS 与 Linux 上有：Windows 的应用数据目录不随环境变量走，隔离不了。
#![cfg(unix)]

mod client;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use hs_m3u8_core::{Engine, Proxy, Source, Url};
use serde_json::{Value, json};
use solen_app::PluginConfig;
use solen_app::plugin::{ClaimDecision, ClaimIndex, Index, PluginClaims};
use tokio::runtime::Runtime;

use self::client::Client;

/// 点播的 HLS，有几档画质。
const HLS: &str = "https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8";
/// 支持范围请求的文件，约 140 MB 与 300 MB。
const FILE: &str = "https://download.blender.org/release/Blender2.79/blender-2.79b-windows64.zip";
const LARGE: &str =
    "https://download.blender.org/release/Blender4.2/blender-4.2.0-linux-x64.tar.xz";
/// 网页视频（Big Buck Bunny）：不按出口的地区与 IP 限制。按出口限制的 YouTube 与 B 站见 solen-app 的验收。
const VIDEO: &str = "https://archive.org/details/BigBuckBunny_124";

/// 空的主目录，用完删掉。
struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Home {
        let home = std::env::temp_dir().join(format!("solen-app-{name}-{}", std::process::id()));
        std::fs::create_dir_all(home.join("Downloads")).unwrap();
        Home(home)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // 删不掉的留在系统的临时目录里
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

struct App {
    home: PathBuf,
    process: Child,
}

impl App {
    fn start(home: &Path) -> App {
        let program = std::env::var_os("SOLEN_APP").expect("SOLEN_APP 为应用的程序文件");
        let process = Command::new(program)
            .args(["--control-port", "0"])
            .env("HOME", home)
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .spawn()
            .unwrap();
        App {
            home: home.to_path_buf(),
            process,
        }
    }

    fn control_file(&self) -> PathBuf {
        let data = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/share"
        };
        self.home.join(data).join("solen/control.json")
    }

    async fn client(&self) -> Client {
        let file = self.control_file();
        let started = Instant::now();
        let told: Value = loop {
            if let Ok(text) = std::fs::read(&file) {
                break serde_json::from_slice(&text).unwrap();
            }
            assert!(started.elapsed() < Duration::from_secs(30), "应用没有起来");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let mut client = Client::connect(&format!("ws://127.0.0.1:{}/v1", told["port"])).await;
        client
            .call("auth", json!({ "token": told["token"] }))
            .await
            .unwrap();
        client
    }

    /// 等应用自己退出。
    async fn exited(&mut self) -> ExitStatus {
        let started = Instant::now();
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                return status;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "应用没有退出");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // 已退出的不用管
        let _exited = self.process.kill();
        let _status = self.process.wait();
    }
}

/// 保存到主目录下的 Downloads。
async fn save_into(client: &mut Client, home: &Home) {
    let folder = home.0.join("Downloads");
    client
        .call("settings.set", json!({ "folder": folder }))
        .await
        .unwrap();
    client.until(|method, _| method == "settings.changed").await;
}

/// 联网样本沿用测试机的系统代理，应用默认设置保持直连。
async fn paste(client: &mut Client, text: &str) -> i64 {
    let pasted = client
        .call("tasks.paste", json!({ "text": text, "proxy": "system" }))
        .await
        .unwrap();
    pasted["lines"][0]["id"]
        .as_i64()
        .unwrap_or_else(|| panic!("没有建成任务：{pasted}"))
}

async fn act(client: &mut Client, id: i64, action: &str) {
    client
        .call("tasks.act", json!({ "id": id, "action": action }))
        .await
        .unwrap();
}

/// 等任务 `id` 停下等用户，返回可选项。
async fn offer(client: &mut Client, id: i64) -> Value {
    let asked = client
        .until(|method, params| {
            params["id"] == id
                && ((method == "task.stage" && params["stage"]["kind"] == "asking")
                    || (method == "task.ended" && params["status"]["kind"] != "waiting"))
        })
        .await;
    if asked.get("status").is_some() {
        let got = client.call("tasks.get", json!({"id": id})).await.unwrap();
        panic!(
            "选档前任务已结束，类型 {}，状态 {}",
            got["task"]["kind"], asked["status"]
        );
    }
    asked["stage"]["offer"].clone()
}

/// 等任务 `id` 停下，状态须为 `status`。
async fn ended(client: &mut Client, id: i64, status: &str) {
    let ended = client
        .until(|method, params| {
            method == "task.ended" && params["id"] == id && params["status"]["kind"] != "waiting"
        })
        .await;
    assert_eq!(ended["status"]["kind"], status, "{ended}");
}

/// 等任务 `id` 下了一部分。
async fn downloading(client: &mut Client, id: i64) {
    client
        .until(|method, params| {
            method == "task.progress"
                && params["id"] == id
                && params["progress"]["bytes"]
                    .as_u64()
                    .is_some_and(|bytes| bytes > 0)
        })
        .await;
}

/// 已完成的任务 `id` 的输出，须有内容。
async fn output(client: &mut Client, id: i64) -> u64 {
    let got = client.call("tasks.get", json!({ "id": id })).await.unwrap();
    let path = got["task"]["outputs"][0].as_str().unwrap();
    let size = std::fs::metadata(path).unwrap().len();
    assert!(size > 0, "{path} 是空的");
    println!("{path}：{size} 字节");
    size
}

#[test]
#[ignore = "联网并打开应用，由 make acceptance_app 运行"]
fn the_packaged_app_downloads_and_keeps_tasks_across_restarts() {
    let home = Home::new("restart");
    Runtime::new().unwrap().block_on(async {
        let mut app = App::start(&home.0);
        let mut client = app.client().await;
        save_into(&mut client, &home).await;

        let refused = client
            .call("tasks.paste", json!({ "text": "不是链接" }))
            .await
            .unwrap();
        assert_eq!(refused["lines"][0]["error"]["message"], "invalid-input");

        println!("HLS：选最低的一档");
        let id = paste(&mut client, HLS).await;
        let asked = offer(&mut client, id).await;
        let lowest = asked["hls"]["variants"]
            .as_array()
            .unwrap()
            .iter()
            .min_by_key(|variant| variant["bandwidth"].as_u64())
            .unwrap()["index"]
            .clone();
        let answer = json!({ "kind": "hls", "variant": lowest, "output": "mp4" });
        client
            .call("tasks.choose", json!({ "id": id, "answer": answer }))
            .await
            .unwrap();
        ended(&mut client, id, "done").await;
        output(&mut client, id).await;

        println!("文件：暂停再继续");
        let id = paste(&mut client, FILE).await;
        assert_eq!(offer(&mut client, id).await["kind"], "confirm");
        let folder = home.0.join("Archives");
        client
            .call(
                "tasks.choose",
                json!({
                    "id": id, "answer": { "kind": "file", "name": "Blender", "folder": folder }
                }),
            )
            .await
            .unwrap();
        downloading(&mut client, id).await;
        act(&mut client, id, "pause").await;
        ended(&mut client, id, "paused").await;
        act(&mut client, id, "resume").await;
        ended(&mut client, id, "done").await;
        output(&mut client, id).await;

        assert!(folder.join("Blender.zip").is_file());

        println!("有任务在运行时退出，再打开");
        client
            .call("settings.set", json!({"confirmBeforeStart": false}))
            .await
            .unwrap();
        let id = paste(&mut client, LARGE).await;
        downloading(&mut client, id).await;
        let asked = client.call("app.quit", json!({})).await.unwrap();
        assert_eq!(
            (&asked["quitting"], &asked["tasks"]),
            (&json!(false), &json!(1))
        );
        let quitting = client
            .call("app.quit", json!({ "force": true }))
            .await
            .unwrap();
        assert_eq!(quitting["quitting"], true);
        assert!(app.exited().await.success());
        assert!(!app.control_file().exists());

        let mut app = App::start(&home.0);
        let mut client = app.client().await;
        let listed = client.call("tasks.list", json!({})).await.unwrap();
        let tasks = listed["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 3);
        assert_eq!(tasks[2]["status"]["kind"], "paused");
        assert_eq!(tasks[2]["proxy"], "system");
        assert_eq!(
            client.call("settings.get", json!({})).await.unwrap()["proxy"],
            "direct"
        );
        act(&mut client, id, "resume").await;
        downloading(&mut client, id).await;
        act(&mut client, id, "discard").await;
        client
            .until(|method, params| method == "task.removed" && params["id"] == id)
            .await;
        let quitting = client.call("app.quit", json!({})).await.unwrap();
        assert_eq!(quitting["quitting"], true);
        assert!(app.exited().await.success());
    });
}

/// 从默认仓库的声明中按网址找插件，安装、权限确认与就绪检查均走桌面控制协议。
async fn install_for(client: &mut Client, home: &Home, url: &str) {
    let cfg = PluginConfig::official(home.0.join("plugins"), None);
    let mut source = Source::new(cfg.index);
    source.http.proxy = Proxy::System;
    let engine = Engine::new(1.try_into().unwrap());
    let fetched = engine.fetch(&source, 16 << 20).await.unwrap();
    let index = Index::parse(&fetched.body).unwrap();
    assert_eq!(index.repository, cfg.repository);
    let rules = index
        .plugins
        .iter()
        .map(|p| PluginClaims {
            id: p.id.clone(),
            rules: p.claims.clone(),
        })
        .collect::<Vec<_>>();
    let claims = ClaimIndex::build(&rules, Default::default()).unwrap();
    let ClaimDecision::Plugin(id) = claims.lookup_sync(&Url::parse(url).unwrap()).unwrap() else {
        panic!("默认仓库中没有可用插件支持 {url}");
    };
    let from = json!({"kind":"repo","id":id,"channel":"stable"});
    let info = client.call("plugins.inspect", from.clone()).await.unwrap();
    let permissions = &info["permissions"];
    assert_eq!(info["id"], id);
    assert!(
        permissions
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p == "any-host" || p == "browser-cookies"),
        "待核对的新增权限 {permissions}"
    );
    client
        .call(
            "plugins.install",
            json!({"id":id, "from":from,"permissions":permissions}),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(600), async {
        loop {
            client
                .until(|method, params| method == "plugin.changed" && params["id"] == id)
                .await;
            let listed = client.call("plugins.list", json!({})).await.unwrap();
            let plugin = listed["plugins"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == id)
                .unwrap();
            match plugin["state"]["kind"].as_str() {
                Some("ready") => {
                    assert_eq!(plugin["enabled"], true);
                    assert_eq!(plugin["commit"], info["commit"]);
                    println!("{id} {} 已就绪", plugin["version"]);
                    return;
                }
                Some("installing") => {}
                _ => panic!("安装插件 {id} 失败，状态 {}", plugin["state"]),
            }
        }
    })
    .await
    .expect("等待插件安装超时");
}

async fn check_video(client: &mut Client, id: i64, height: u64, seconds: f64, audio: bool) {
    ended(client, id, "done").await;
    let got = client.call("tasks.get", json!({"id":id})).await.unwrap();
    let path = got["task"]["outputs"][0].as_str().unwrap();
    assert_eq!(
        got["task"]["result"]["bytes"],
        std::fs::metadata(path).unwrap().len()
    );
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,height:format=duration",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .expect("联网视频验收需要 ffprobe");
    assert!(probe.status.success(), "{probe:?}");
    let media: Value = serde_json::from_slice(&probe.stdout).unwrap();
    println!("{path} {media}");
    let streams = media["streams"].as_array().unwrap();
    assert!(
        streams
            .iter()
            .any(|s| s["codec_type"] == "video" && s["height"] == height)
    );
    if audio {
        assert!(streams.iter().any(|s| s["codec_type"] == "audio"));
    }
    let duration: f64 = media["format"]["duration"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        (duration - seconds).abs() < 1.0,
        "时长 {duration}，预期 {seconds}"
    );
}

#[test]
#[ignore = "联网并打开应用，由 make acceptance_app 运行"]
fn the_sample_page_works_without_plugins() {
    let home = Home::new("sample");
    Runtime::new().unwrap().block_on(async {
        let mut app = App::start(&home.0);
        let mut client = app.client().await;
        save_into(&mut client, &home).await;
        let id = paste(&mut client, "https://solenapp.org/watch/second-contact/").await;
        let mut asked = offer(&mut client, id).await;
        if asked["kind"] == "streams" {
            let index = asked["streams"]
                .as_array()
                .unwrap()
                .iter()
                .position(|s| s["kind"] == "hls")
                .unwrap();
            client
                .call(
                    "tasks.choose",
                    json!({"id":id,"answer":{"kind":"stream","index":index}}),
                )
                .await
                .unwrap();
            asked = offer(&mut client, id).await;
        }
        assert_eq!(asked["kind"], "quality", "{asked}");
        let variant = &asked["hls"]["variants"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["resolution"] == json!([1280, 720]))
            .unwrap()["index"];
        client
            .call(
                "tasks.choose",
                json!({"id":id,"answer":{"kind":"hls","variant":variant,"output":"mp4"}}),
            )
            .await
            .unwrap();
        check_video(&mut client, id, 720, 8.0, false).await;
        assert_eq!(
            client.call("app.quit", json!({})).await.unwrap()["quitting"],
            true
        );
        assert!(app.exited().await.success());
    });
}

#[test]
#[ignore = "联网并打开应用，由 make acceptance_app 运行"]
fn a_web_video_is_downloaded_with_a_matching_plugin() {
    let home = Home::new("web");
    Runtime::new().unwrap().block_on(async {
        let mut app = App::start(&home.0);
        let mut client = app.client().await;
        save_into(&mut client, &home).await;
        // 安装包请求属于应用。安装完成后恢复直连，单独指定视频任务的连接方式。
        client
            .call("settings.set", json!({"proxy":"system"}))
            .await
            .unwrap();
        install_for(&mut client, &home, VIDEO).await;
        client
            .call("settings.set", json!({"proxy":"direct"}))
            .await
            .unwrap();
        let id = paste(&mut client, VIDEO).await;
        let asked = offer(&mut client, id).await;
        assert_eq!(asked["kind"], "web-quality", "{asked}");
        let choices = asked["choices"].as_array().unwrap();
        let (choice, _) = choices
            .iter()
            .enumerate()
            .filter(|(_, choice)| !choice["height"].is_null())
            .min_by_key(|(_, choice)| choice["height"].as_u64())
            .unwrap();
        let answer = json!({ "kind": "web", "choice": choice });
        client
            .call("tasks.choose", json!({ "id": id, "answer": answer }))
            .await
            .unwrap();
        check_video(
            &mut client,
            id,
            choices[choice]["height"].as_u64().unwrap(),
            596.5,
            true,
        )
        .await;
        assert_eq!(
            client.call("app.quit", json!({})).await.unwrap()["quitting"],
            true
        );
        assert!(app.exited().await.success());
    });
}
