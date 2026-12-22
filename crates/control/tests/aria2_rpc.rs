//! 本机 aria2 JSON-RPC 2.0 兼容层端到端集成测试。

use std::num::NonZeroUsize;
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use serde_json::{Value, json};
use solen_app::{PluginConfig, Service, Store, TorrentNetwork};
use solen_control::{Aria2Options, Aria2Server};
use tokio::net::TcpListener;

async fn rpc_post(port: u16, origin: Option<&str>, payload: Value) -> (u16, Value) {
    let body = serde_json::to_vec(&payload).unwrap();
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let origin_header = origin
        .map(|o| format!("Origin: {o}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "POST /jsonrpc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n{origin_header}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.write_all(&body).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8(raw).unwrap();
    let (head, json_body) = text.split_once("\r\n\r\n").unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, serde_json::from_str(json_body).unwrap())
}

#[test]
fn aria2_rpc_enforces_auth_path_safety_and_supports_core_methods() {
    let dir = std::env::temp_dir().join(format!("solen-aria2-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let save_dir = dir.join("downloads");
    std::fs::create_dir_all(&save_dir).unwrap();

    let store = Store::open(&dir.join("tasks.sqlite")).unwrap();
    let (service, _events) = Service::new(
        store,
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig::without_plugins(dir.join("plugins")),
    )
    .unwrap();
    service.set_confirm_before_start(false).unwrap();

    let secret = "solen-aria2-test-secret-0123456789";
    let server = Aria2Server::start(
        solen_app::Handle::clone(&service),
        Aria2Options {
            port: 0,
            secret: secret.to_owned(),
            default_folder: save_dir.clone(),
            temp_dir: dir.join("tmp"),
        },
    )
    .unwrap();
    let port = server.port();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let (file_url, file_server) = rt.block_on(async {
        let app = Router::new().route(
            "/sample.bin",
            get(|| async {
                (
                    [
                        ("content-type", "application/octet-stream"),
                        ("accept-ranges", "bytes"),
                    ],
                    b"aria2-rpc-downloaded-bytes-1234567890".as_slice(),
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/sample.bin"), handle)
    });

    rt.block_on(async {
        // 1. 缺 token 或错误 token 必须返回 Unauthorized；外站 Origin 在 HTTP 层直接 403 拒绝
        let (_, unauth) = rpc_post(
            port,
            None,
            json!({ "jsonrpc": "2.0", "id": "1", "method": "aria2.getVersion", "params": [] }),
        )
        .await;
        assert_eq!(unauth["error"]["code"], 1);
        assert_eq!(unauth["error"]["message"], "Unauthorized");

        let (_, wrong) = rpc_post(
            port,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": "2",
                "method": "aria2.getVersion",
                "params": ["token:wrong-secret"]
            }),
        )
        .await;
        assert_eq!(wrong["error"]["code"], 1);

        // 2. 正确 token 调用 getVersion
        let token_param = format!("token:{secret}");
        let (_, ver) = rpc_post(
            port,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": "3",
                "method": "aria2.getVersion",
                "params": [token_param]
            }),
        )
        .await;
        assert!(ver["result"]["version"].as_str().is_some());

        // 3. 拦截非安全协议 file:// 与路径穿越 dir / out
        let (_, bad_scheme) = rpc_post(
            port,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": "4",
                "method": "aria2.addUri",
                "params": [token_param, ["file:///etc/passwd"]]
            }),
        )
        .await;
        assert_eq!(bad_scheme["error"]["code"], -32602);

        let (_, bad_dir) = rpc_post(
            port,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": "5",
                "method": "aria2.addUri",
                "params": [token_param, [file_url], { "dir": "/tmp/../etc" }]
            }),
        )
        .await;
        assert_eq!(bad_dir["error"]["code"], -32602);

        let (_, bad_out) = rpc_post(
            port,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": "6",
                "method": "aria2.addUri",
                "params": [token_param, [file_url], { "out": "../evil.sh" }]
            }),
        )
        .await;
        assert_eq!(bad_out["error"]["code"], -32602);

        // 3.5 外站网页 Origin 必须直接 403 拒绝（绝不反射任意 Origin）
        let (evil_status, _) = rpc_post(
            port,
            Some("https://evil.example"),
            json!({
                "jsonrpc": "2.0",
                "id": "6b",
                "method": "aria2.getVersion",
                "params": [token_param]
            }),
        )
        .await;
        assert_eq!(evil_status, 403);

        // 3.6 Windows 盘符 out（如 C:evil.txt）必须被拒绝
        let (_, bad_drive_out) = rpc_post(
            port,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": "6c",
                "method": "aria2.addUri",
                "params": [token_param, [file_url], { "out": "C:evil.txt" }]
            }),
        )
        .await;
        assert_eq!(bad_drive_out["error"]["code"], -32602);

        // 4. 正常 addUri 并经 tellStatus / tellStopped 验证下载完成
        let (_, added) = rpc_post(
            port,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": "7",
                "method": "aria2.addUri",
                "params": [token_param, [file_url], { "dir": save_dir.display().to_string() }]
            }),
        )
        .await;
        let gid = added["result"].as_str().unwrap().to_owned();
        assert_eq!(gid.len(), 16);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let (_, st) = rpc_post(
                port,
                None,
                json!({
                    "jsonrpc": "2.0",
                    "id": "8",
                    "method": "aria2.tellStatus",
                    "params": [token_param, gid]
                }),
            )
            .await;
            if st["result"]["status"] == "complete" {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "aria2 任务未完成");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // 5. system.multicall（同时验证子调用未鉴权被拒绝 + 正常调用返回结果数组）
        let (_, multi) = rpc_post(
            port,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": "9",
                "method": "system.multicall",
                "params": [[
                    { "methodName": "aria2.getVersion", "params": [token_param] },
                    { "methodName": "aria2.tellStopped", "params": [token_param, 0, 10] },
                    { "methodName": "aria2.tellActive", "params": ["token:bad"] }
                ]]
            }),
        )
        .await;
        let arr = multi["result"].as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert!(arr[0][0]["version"].is_string());
        assert_eq!(arr[1][0].as_array().unwrap().len(), 1);
        assert_eq!(arr[2]["code"], 1);

        // 6. 未实现方法返回标准 -32601
        let (_, unimpl) = rpc_post(
            port,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": "10",
                "method": "aria2.shutdown",
                "params": [token_param]
            }),
        )
        .await;
        assert_eq!(unimpl["error"]["code"], -32601);

        // 7. removeDownloadResult 清理记录
        let (_, removed) = rpc_post(
            port,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": "11",
                "method": "aria2.removeDownloadResult",
                "params": [token_param, gid]
            }),
        )
        .await;
        assert_eq!(removed["result"], "OK");
    });

    file_server.abort();
    drop(server);
    let _ = service.close();
    let _ = std::fs::remove_dir_all(&dir);
}
