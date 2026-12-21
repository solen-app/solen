//! 端到端集成测试：真实拉起 `solen` 主程序二进制的 Native Messaging stdio 桥接模式。
//!
//! 验证：
//! 1. 清单 `"path"` 直接指向 `solen`（无命令行参数），仅凭浏览器标准 `argv`（Chromium `chrome-extension://<id>/`
//!    与 Firefox `<manifest.json> browser-extension@solenapp.org`）即可进入轻量无界面 stdio 模式；
//! 2. 主程序未运行时返回 `appRunning: false` 与 `accepted: false`，绝不污染 stdout 帧头；
//! 3. 主程序桥接监听器在线时，经本机鉴权 IPC（Unix domain socket / Windows named pipe + CSPRNG 令牌）完成
//!    `hello` / `download` / `download_batch` 往返，主实例退出后，浏览器仍保持管道打开时宿主也能退出。

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

fn temp_env_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("solen-nm-e2e-{tag}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 按当前平台构造隔离运行环境（可执行文件路径、环境变量、对应的 `<data_dir>/browser-bridge.json` 路径），
/// 避免触碰本机真实数据目录。
///
/// Windows 上 `dirs::data_local_dir()` 读取 Win32 Known Folder（不随 `LOCALAPPDATA` 环境变量变化），
/// 因此在临时目录放置 `solen.exe` 与同级 `data/` 目录，直接按 Windows 便携数据目录规则隔离并同步验证便携路径。
fn isolated_env(root: &Path) -> (PathBuf, Vec<(&'static str, OsString)>, PathBuf) {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_solen"));
    #[cfg(target_os = "macos")]
    {
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let bridge = home
            .join("Library")
            .join("Application Support")
            .join("solen")
            .join("browser-bridge.json");
        (bin, vec![("HOME", home.into_os_string())], bridge)
    }
    #[cfg(target_os = "linux")]
    {
        let home = root.join("home");
        let xdg = root.join("xdg_data");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&xdg).unwrap();
        let bridge = xdg.join("solen").join("browser-bridge.json");
        (
            bin,
            vec![
                ("HOME", home.into_os_string()),
                ("XDG_DATA_HOME", xdg.into_os_string()),
            ],
            bridge,
        )
    }
    #[cfg(target_os = "windows")]
    {
        let app_dir = root.join("app");
        let data_dir = app_dir.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let portable_exe = app_dir.join("solen.exe");
        if std::fs::hard_link(&bin, &portable_exe).is_err() {
            std::fs::copy(&bin, &portable_exe).unwrap();
        }
        let mut envs = Vec::new();
        if let Some(bin_dir) = bin.parent() {
            let mut paths = vec![bin_dir.to_path_buf()];
            if let Some(existing) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&existing));
            }
            if let Ok(joined) = std::env::join_paths(paths) {
                envs.push(("PATH", joined));
            }
        }
        let bridge = solen_app::DataDir::resolve(Some(&app_dir), None, None)
            .unwrap()
            .browser_bridge();
        (portable_exe, envs, bridge)
    }
}

fn write_frame(w: &mut impl Write, msg: &Value) {
    let bytes = serde_json::to_vec(msg).unwrap();
    let len = u32::try_from(bytes.len()).unwrap();
    w.write_all(&len.to_ne_bytes()).unwrap();
    w.write_all(&bytes).unwrap();
    w.flush().unwrap();
}

fn read_frame(r: &mut impl Read) -> Value {
    let mut header = [0u8; 4];
    r.read_exact(&mut header).unwrap();
    let len = u32::from_ne_bytes(header) as usize;
    assert!(len > 0 && len <= 1024 * 1024, "非法帧长度：{len}");
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).unwrap();
    serde_json::from_slice(&buf).unwrap()
}

#[test]
fn chromium_invocation_offline_reports_not_running_without_stdout_noise() {
    let root = temp_env_dir("chrome-offline");
    let (bin, envs, _bridge_file) = isolated_env(&root);

    let mut cmd = Command::new(&bin);
    cmd.arg(format!(
        "chrome-extension://{}/",
        solen_app::CHROMIUM_EXTENSION_ID
    ))
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    for (k, v) in &envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    write_frame(
        &mut stdin,
        &json!({
            "id": 1,
            "type": "hello",
            "browser": "chrome",
            "extensionVersion": "0.7.0"
        }),
    );
    let hello = read_frame(&mut stdout);
    assert_eq!(hello["id"], 1);
    assert_eq!(hello["ok"], true);
    assert_eq!(hello["appRunning"], false);

    // 主程序未运行时交接下载必须明确返回 accepted: false，保证浏览器保留原下载不丢单
    write_frame(
        &mut stdin,
        &json!({
            "id": 2,
            "type": "download",
            "browser": "chrome",
            "extensionVersion": "0.7.0",
            "mode": "auto",
            "method": "GET",
            "url": "https://example.test/file.zip"
        }),
    );
    let dl = read_frame(&mut stdout);
    assert_eq!(dl["id"], 2);
    assert_eq!(dl["ok"], false);
    assert_eq!(dl["accepted"], false);
    assert_eq!(dl["code"], "app-not-running");

    // 主程序未运行时批量交接同样必须明确返回 accepted: false，绝不静默丢弃
    write_frame(
        &mut stdin,
        &json!({
            "id": 3,
            "type": "download_batch",
            "browser": "chrome",
            "extensionVersion": "0.7.0",
            "pageTitle": "Offline Page",
            "pageUrl": "https://example.test/page",
            "incognito": true,
            "items": [
                { "url": "https://example.test/a.zip" },
                { "url": "https://example.test/b.zip" }
            ]
        }),
    );
    let batch_dl = read_frame(&mut stdout);
    assert_eq!(batch_dl["id"], 3);
    assert_eq!(batch_dl["ok"], false);
    assert_eq!(batch_dl["accepted"], false);
    assert_eq!(batch_dl["appRunning"], false);
    assert_eq!(batch_dl["code"], "app-not-running");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "stdin 结束后应正常退出，实际：{status}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn firefox_invocation_forwards_requests_through_authenticated_bridge() {
    let root = temp_env_dir("firefox-online");
    let (bin, envs, bridge_file) = isolated_env(&root);
    let (mut rx, listener) = solen_instance::listen_bridge(&bridge_file).unwrap();

    // 模拟运行中的 Solen 主实例处理 3 条桥接请求（hello / download / download_batch）
    let server_thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            for _ in 0..3 {
                let req = rx.recv().await.expect("应收到桥接请求");
                let id = req.payload["id"].clone();
                let req_type = req.payload["type"].as_str().unwrap_or("");
                let reply = match req_type {
                    "hello" => json!({
                        "id": id,
                        "ok": true,
                        "connected": true,
                        "appRunning": true,
                        "callerHint": req.payload["_caller"],
                        "rules": {
                            "autoTakeover": true,
                            "minSizeBytes": 2_000_000,
                            "extensions": ["zip", "mp4"],
                            "excludedSites": []
                        }
                    }),
                    "download" => json!({
                        "id": id,
                        "ok": true,
                        "accepted": true,
                        "appRunning": true,
                        "taskId": 42
                    }),
                    "download_batch" => json!({
                        "id": id,
                        "ok": true,
                        "accepted": true,
                        "appRunning": true,
                        "kind": "batch",
                        "batchId": 9,
                        "itemCount": req.payload["items"].as_array().map_or(0, Vec::len),
                        "pageTitle": req.payload["pageTitle"]
                    }),
                    _ => json!({ "id": id, "ok": false }),
                };
                req.respond(reply);
            }
        });
    });

    let manifest_arg = root.join("org.solenapp.solen.json");
    let mut cmd = Command::new(&bin);
    cmd.arg(&manifest_arg)
        .arg(solen_app::FIREFOX_EXTENSION_ID)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in &envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    write_frame(
        &mut stdin,
        &json!({
            "id": 10,
            "type": "hello",
            "browser": "firefox",
            "extensionVersion": "0.7.0"
        }),
    );
    let hello = read_frame(&mut stdout);
    assert_eq!(hello["id"], 10);
    assert_eq!(hello["ok"], true);
    assert_eq!(hello["appRunning"], true);
    assert_eq!(hello["callerHint"], "firefox");
    assert_eq!(hello["rules"]["minSizeBytes"], 2_000_000);

    write_frame(
        &mut stdin,
        &json!({
            "id": 11,
            "type": "download",
            "browser": "firefox",
            "extensionVersion": "0.7.0",
            "mode": "manual",
            "method": "GET",
            "url": "https://example.test/video.mp4"
        }),
    );
    let dl = read_frame(&mut stdout);
    assert_eq!(dl["id"], 11);
    assert_eq!(dl["ok"], true);
    assert_eq!(dl["accepted"], true);
    assert_eq!(dl["taskId"], 42);

    write_frame(
        &mut stdin,
        &json!({
            "id": 12,
            "type": "download_batch",
            "browser": "firefox",
            "extensionVersion": "0.7.0",
            "pageTitle": "Firefox Batch Page",
            "pageUrl": "https://example.test/videos",
            "incognito": false,
            "items": [
                { "url": "https://example.test/v1.mp4", "filename": "v1.mp4" },
                { "url": "https://example.test/v2.m3u8", "filename": "v2.m3u8", "format": "HLS" }
            ]
        }),
    );
    let batch = read_frame(&mut stdout);
    assert_eq!(batch["id"], 12);
    assert_eq!(batch["ok"], true);
    assert_eq!(batch["accepted"], true);
    assert_eq!(batch["kind"], "batch");
    assert_eq!(batch["batchId"], 9);
    assert_eq!(batch["itemCount"], 2);
    assert_eq!(batch["pageTitle"], "Firefox Batch Page");

    server_thread.join().unwrap();
    drop(listener);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            drop(stdin);
            child.wait().unwrap();
            panic!("主实例退出后宿主仍在等待浏览器关闭管道");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(status.success(), "退出状态：{status}");
    let _ = std::fs::remove_dir_all(&root);
}
