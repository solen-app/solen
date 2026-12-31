//! 默认关闭的分权本机 MCP Server 端到端集成测试：
//! - 默认关闭拒绝（-32003）、独立 Bearer Token 鉴权（401）、Host/Origin 防 DNS Rebinding（403）与 405；
//! - 三级分权开关独立拦截；
//! - 查询输出全程经 `redact` 剥离敏感凭据与签名参数；
//! - 真实 QuickJS 插件聚合搜索：强制排除标记 `adult` 的实例、单源超时不阻塞；
//! - `solen_create_download` 幂等键 + 同归一化 URL 在途查重防重下；
//! - 验收场景 L：删除本地文件、安装/卸载/升级插件、修改安全设置、读取/授予账号凭据等高危越权操作全部硬拒绝；
//! - `mcp.json` 权限检查与 `solen --mcp-stdio` 桥接端到端转发。

use std::io::Cursor;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use hs_m3u8_core::{Proxy, Url};
use serde_json::{Value, json};
use solen_app::plugin::{Bundle, Bundled};
use solen_app::{
    Accept, Events, GitHub, InstallFrom, PluginConfig, PluginState, Service, Store, TorrentNetwork,
};
use solen_control::{
    ERR_PERMISSION_DENIED, MCP_PROTOCOL_VERSION, McpOptions, McpServer, new_token,
    run_mcp_stdio_bridge_io,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::runtime::Runtime;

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
            let dist = workspace_root().join("third_party/runtime/dist");
            let env = std::fs::read_to_string(dist.join("bundle.env"))
                .expect("缺少 third_party/runtime/dist/bundle.env，请先运行 make runtime");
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

struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn test_dir(name: &str) -> TempDir {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("solen-mcp-test-{}-{name}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

async fn raw_http(
    port: u16,
    method: &str,
    host: &str,
    origin: Option<&str>,
    auth: Option<&str>,
    body: Option<&Value>,
) -> (u16, String) {
    let payload = body
        .map(|v| serde_json::to_vec(v).unwrap())
        .unwrap_or_default();
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let mut req = format!("{method} /mcp HTTP/1.1\r\nHost: {host}\r\n");
    if let Some(o) = origin {
        req.push_str(&format!("Origin: {o}\r\n"));
    }
    if let Some(a) = auth {
        req.push_str(&format!("Authorization: {a}\r\n"));
    }
    req.push_str(&format!(
        "Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    ));
    stream.write_all(req.as_bytes()).await.unwrap();
    if !payload.is_empty() {
        stream.write_all(&payload).await.unwrap();
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8(raw).unwrap();
    let (head, body_text) = text.split_once("\r\n\r\n").unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, body_text.to_owned())
}

async fn mcp_call(port: u16, token: &str, payload: Value) -> (u16, Value) {
    let auth = format!("Bearer {token}");
    let host = format!("127.0.0.1:{port}");
    let (status, body) = raw_http(port, "POST", &host, None, Some(&auth), Some(&payload)).await;
    let json = if body.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("invalid json `{body}`: {e}"))
    };
    (status, json)
}

fn write_qjs_search_plugin(dir: &Path, id: &str, adult_setting: bool, delay_ms: u64, title: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let mut settings = Vec::new();
    if adult_setting {
        settings.push(json!({
            "key": "adult",
            "title": "Adult",
            "type": "bool",
            "default": true
        }));
    }
    let manifest = json!({
        "protocol": 3,
        "id": id,
        "min_solen_version": "0.8.0",
        "name": title,
        "version": "1.0.0",
        "entry": "main.mjs",
        "runtimes": ["quickjs"],
        "ops": ["generic.search", "generic.list"],
        "settings": settings,
        "provides": {
            "generic": {
                "version": 1,
                "search": { "filters": [] },
                "lists": [
                    { "id": "home", "title": "Home" }
                ]
            }
        }
    });
    std::fs::write(
        dir.join("plugin.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let body = if delay_ms > 0 {
        format!(
            r#"
solen.meta({{ id: "{id}", version: "1.0.0", protocol: 3, ops: ["generic.search", "generic.list"], contracts: {{ generic: 1 }} }});
solen.serve(async (ctx, req) => {{
  await new Promise((resolve) => setTimeout(resolve, {delay_ms}));
  return {{
    title: "Slow",
    view: "rows",
    sections: [{{ items: [{{ id: "s1", title: "Slow Item", open: {{ kind: "download", url: "https://slow.example/a.bin" }} }}] }}]
  }};
}});
"#
        )
    } else {
        format!(
            r#"
solen.meta({{ id: "{id}", version: "1.0.0", protocol: 3, ops: ["generic.search", "generic.list"], contracts: {{ generic: 1 }} }});
solen.serve(async (ctx, req) => {{
  const q = req.q || req.target || "home";
  return {{
    title: "{title}",
    view: "rows",
    sections: [
      {{
        items: [
          {{
            id: "{id}-1",
            title: "{title} Result for " + q,
            badges: ["HD"],
            open: {{
              kind: "download",
              url: "https://user:topsecret@cdn.example.test/file.mp4?token=LEAK_ME_NOT&ok=1",
              headers: {{ "Authorization": "Bearer SHOULD_NOT_LEAK" }}
            }}
          }},
          {{
            id: "{id}-adult-item",
            title: "Tagged Adult Item",
            badges: ["18+"],
            open: {{ kind: "download", url: "https://cdn.example.test/adult.mp4" }}
          }}
        ]
      }}
    ]
  }};
}});
"#
        )
    };
    std::fs::write(dir.join("main.mjs"), body).unwrap();
}

fn wait_plugin_ready(rt: &Runtime, service: &Service, events: &mut Events, id: &str) {
    rt.block_on(async {
        loop {
            if let Some(info) = service.plugins().into_iter().find(|p| p.id == id) {
                match info.state {
                    PluginState::Ready => return,
                    PluginState::Installing(_) | PluginState::Updating(_) => {}
                    other => panic!("插件 {id} 安装失败：{other:?}"),
                }
            }
            if events.recv().await.is_none() {
                panic!("事件通道提前关闭");
            }
        }
    });
}

#[test]
fn mcp_security_least_privilege_redaction_adult_exclusion_idempotency_and_stdio_bridge() {
    let rt = Runtime::new().unwrap();
    let dir = test_dir("full");
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let mcp_file = dir.join("mcp.json");

    let (service, mut events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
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
        },
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();
    service.set_folder(&downloads).unwrap();

    // 默认设置全部关闭
    let initial = service.settings().unwrap();
    assert!(!initial.mcp_enabled);
    assert!(!initial.mcp_allow_query);
    assert!(!initial.mcp_allow_search);
    assert!(!initial.mcp_allow_create);

    // 启动 MCP Server（独立高熵令牌）
    let token = new_token().unwrap();
    let server = McpServer::start(
        solen_app::Handle::clone(&service),
        McpOptions {
            port: 0,
            token: token.clone(),
            file: mcp_file.clone(),
        },
    )
    .unwrap();
    let port = server.port();
    assert!(mcp_file.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&mcp_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "mcp.json 必须严格限定 0o600");
    }

    // 1. 认证与 DNS Rebinding / Origin 防护
    rt.block_on(async {
        let host = format!("127.0.0.1:{port}");
        let ping = json!({"jsonrpc":"2.0","id":1,"method":"ping","params":{}});
        // 缺少令牌 -> 401
        let (st, _) = raw_http(port, "POST", &host, None, None, Some(&ping)).await;
        assert_eq!(st, 401);
        // 错误令牌 -> 401
        let (st, _) = raw_http(
            port,
            "POST",
            &host,
            None,
            Some("Bearer wrong-token"),
            Some(&ping),
        )
        .await;
        assert_eq!(st, 401);
        // DNS Rebinding 伪造 Host -> 403
        let (st, _) = raw_http(
            port,
            "POST",
            "attacker.evil:27681",
            None,
            Some(&format!("Bearer {token}")),
            Some(&ping),
        )
        .await;
        assert_eq!(st, 403);
        // 外站网页 Origin -> 403
        let (st, _) = raw_http(
            port,
            "POST",
            &host,
            Some("https://evil.example"),
            Some(&format!("Bearer {token}")),
            Some(&ping),
        )
        .await;
        assert_eq!(st, 403);
        // GET /mcp -> 405
        let (st, _) = raw_http(
            port,
            "GET",
            &host,
            None,
            Some(&format!("Bearer {token}")),
            None,
        )
        .await;
        assert_eq!(st, 405);

        // 总开关默认关闭时：tools/list 和 tools/call 均返回 -32003
        let (st, resp) = mcp_call(
            port,
            &token,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(resp["error"]["code"], ERR_PERMISSION_DENIED);
    });

    // 开启总开关，但三级分权开关仍全部关闭
    service.set_mcp_enabled(true).unwrap();
    rt.block_on(async {
        let (_, init) = mcp_call(port, &token, json!({"jsonrpc":"2.0","id":3,"method":"initialize","params":{}})).await;
        assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);

        let (st, _) = mcp_call(port, &token, json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await;
        assert_eq!(st, 202);

        let (_, list) = mcp_call(port, &token, json!({"jsonrpc":"2.0","id":4,"method":"tools/list","params":{}})).await;
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 0);

        for tool in ["solen_summary", "solen_search", "solen_create_download"] {
            let (_, resp) = mcp_call(
                port,
                &token,
                json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":tool,"arguments":{}}}),
            )
            .await;
            assert_eq!(resp["error"]["code"], ERR_PERMISSION_DENIED, "{tool} 关闭时应拒绝");
        }
    });

    // 2. 仅开启 mcp_allow_create：验证幂等键与同归一化 URL 防重下（且查询/搜索仍拒绝）
    service.set_mcp_allow_create(true).unwrap();
    let created_id = rt.block_on(async {
        let (_, denied_q) = mcp_call(
            port,
            &token,
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"solen_list_tasks","arguments":{}}}),
        )
        .await;
        assert_eq!(denied_q["error"]["code"], ERR_PERMISSION_DENIED);

        let secret_url = "https://alice:SUPER_SECRET_PASS@files.example.test:443/movie.mkv?token=MY_RAW_TOKEN&sig=999#frag1";
        let (_, r1) = mcp_call(
            port,
            &token,
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "solen_create_download",
                    "arguments": {
                        "url": secret_url,
                        "idempotency_key": "mcp-job-42",
                        "paused": true
                    }
                }
            }),
        )
        .await;
        let sc1 = &r1["result"]["structuredContent"];
        assert_eq!(sc1["deduplicated"], false);
        let task_id = sc1["taskId"].as_i64().unwrap();
        let dumped = serde_json::to_string(&r1).unwrap();
        assert!(!dumped.contains("SUPER_SECRET_PASS"), "响应不得包含明文密码");
        assert!(!dumped.contains("MY_RAW_TOKEN"), "响应不得包含明文 token 查询参数");

        // 同 idempotency_key 重试：命中去重
        let (_, r2) = mcp_call(
            port,
            &token,
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": {
                    "name": "solen_create_download",
                    "arguments": {
                        "url": secret_url,
                        "idempotency_key": "mcp-job-42",
                        "paused": true
                    }
                }
            }),
        )
        .await;
        assert_eq!(r2["result"]["structuredContent"]["deduplicated"], true);
        assert_eq!(r2["result"]["structuredContent"]["deduplicationReason"], "idempotency_key");
        assert_eq!(r2["result"]["structuredContent"]["taskId"], task_id);

        // 不同 key 但同归一化 URL 重试：命中在途查重
        let (_, r3) = mcp_call(
            port,
            &token,
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {
                    "name": "solen_create_download",
                    "arguments": {
                        "url": "https://alice:SUPER_SECRET_PASS@files.example.test/movie.mkv?token=MY_RAW_TOKEN&sig=999#frag2",
                        "idempotency_key": "mcp-job-43",
                        "paused": true
                    }
                }
            }),
        )
        .await;
        assert_eq!(r3["result"]["structuredContent"]["deduplicated"], true);
        assert_eq!(r3["result"]["structuredContent"]["deduplicationReason"], "in_flight_url");
        assert_eq!(r3["result"]["structuredContent"]["taskId"], task_id);
        task_id
    });
    assert_eq!(service.tasks().unwrap().len(), 1);

    // 3. 开启 mcp_allow_query：验证脱敏输出
    service.set_mcp_allow_query(true).unwrap();
    rt.block_on(async {
        let (_, list) = mcp_call(
            port,
            &token,
            json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"solen_list_tasks","arguments":{}}}),
        )
        .await;
        let raw = serde_json::to_string(&list).unwrap();
        assert!(!raw.contains("SUPER_SECRET_PASS"));
        assert!(!raw.contains("MY_RAW_TOKEN"));
        assert_eq!(list["result"]["structuredContent"]["count"], 1);

        let (_, one) = mcp_call(
            port,
            &token,
            json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"solen_get_task","arguments":{"task_id":created_id}}}),
        )
        .await;
        let raw_one = serde_json::to_string(&one).unwrap();
        assert!(!raw_one.contains("SUPER_SECRET_PASS"));
        assert!(!raw_one.contains("MY_RAW_TOKEN"));
        assert_eq!(one["result"]["structuredContent"]["taskId"], created_id);
    });

    // 4. 安装 3 个真实 QuickJS 插件（正常快源、adult 标记源、超时慢源）并开启 mcp_allow_search
    let safe_dir = dir.join("p-safe");
    let adult_dir = dir.join("p-adult");
    let slow_dir = dir.join("p-slow");
    write_qjs_search_plugin(&safe_dir, "safe-search", false, 0, "Safe Source");
    write_qjs_search_plugin(&adult_dir, "adult-search", true, 0, "Adult Source");
    write_qjs_search_plugin(&slow_dir, "slow-search", false, 8000, "Slow Source");

    for (id, pdir) in [
        ("safe-search", &safe_dir),
        ("adult-search", &adult_dir),
        ("slow-search", &slow_dir),
    ] {
        service
            .install_plugin(id, InstallFrom::Local(pdir.clone()), Accept::default())
            .unwrap();
        wait_plugin_ready(&rt, &service, &mut events, id);
    }

    service.set_mcp_allow_search(true).unwrap();
    rt.block_on(async {
        // 聚合搜索：adult-search 必须被排除，slow-search 超时（400ms）绝不阻塞 safe-search 返回，且脱敏剥离 Authorization/token
        let (_, sr) = mcp_call(
            port,
            &token,
            json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "tools/call",
                "params": {
                    "name": "solen_search",
                    "arguments": { "query": "solen", "timeout_ms": 2500 }
                }
            }),
        )
        .await;
        let sc = &sr["result"]["structuredContent"];
        assert!(sc["excludedAdultCount"].as_u64().unwrap() >= 1);
        let results = sc["results"].as_array().unwrap();
        assert_eq!(results.len(), 1, "只应返回非成人单条结果，实际返回：{sc}");
        assert_eq!(results[0]["pluginId"], "safe-search");
        let dumped = serde_json::to_string(&sr).unwrap();
        assert!(!dumped.contains("Adult Source"));
        assert!(!dumped.contains("Tagged Adult Item"));
        assert!(!dumped.contains("LEAK_ME_NOT"));
        assert!(!dumped.contains("SHOULD_NOT_LEAK"));
        assert!(!dumped.contains("topsecret"));
        let sources = sc["sources"].as_array().unwrap();
        assert!(
            sources.iter().any(|s| s["pluginId"] == "slow-search" && s["status"] == "timeout"),
            "慢源超时应记录为 timeout 而不阻塞聚合"
        );

        // 显式指定 adult 插件调用 solen_search / solen_list / solen_detail 均被硬拒绝
        for (name, args) in [
            ("solen_search", json!({"query": "x", "plugin_id": "adult-search"})),
            ("solen_list", json!({"plugin_id": "adult-search", "kind": "generic_list", "target": "home"})),
            ("solen_detail", json!({"plugin_id": "adult-search", "target": "home"})),
        ] {
            let (_, denied) = mcp_call(
                port,
                &token,
                json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":name,"arguments":args}}),
            )
            .await;
            assert_eq!(denied["error"]["code"], ERR_PERMISSION_DENIED, "{name} 访问 adult 源必须拒绝");
        }

        // 正常公开无账号插件 solen_detail 正常工作；但传入任何 account_id 或访问 storage_roots 默认必须被硬拒绝（除非用户显式授权）
        let (_, det) = mcp_call(
            port,
            &token,
            json!({
                "jsonrpc": "2.0",
                "id": 14,
                "method": "tools/call",
                "params": { "name": "solen_detail", "arguments": { "plugin_id": "safe-search", "target": "home" } }
            }),
        )
        .await;
        assert_eq!(det["result"]["structuredContent"]["items"].as_array().unwrap().len(), 1);
        assert_eq!(det["result"]["structuredContent"]["untrustedExternalData"], true);

        let (_, unauth_acc) = mcp_call(
            port,
            &token,
            json!({
                "jsonrpc": "2.0",
                "id": 141,
                "method": "tools/call",
                "params": {
                    "name": "solen_list",
                    "arguments": { "plugin_id": "safe-search", "kind": "storage_roots" }
                }
            }),
        )
        .await;
        assert_eq!(
            unauth_acc["error"]["code"], ERR_PERMISSION_DENIED,
            "未在桌面端显式授权的 storage_roots 访问必须返回 -32003：{unauth_acc}"
        );

        let (_, unauth_detail_acc) = mcp_call(
            port,
            &token,
            json!({
                "jsonrpc": "2.0",
                "id": 142,
                "method": "tools/call",
                "params": {
                    "name": "solen_detail",
                    "arguments": { "plugin_id": "safe-search", "target": "home", "account_id": "private-acc" }
                }
            }),
        )
        .await;
        assert_eq!(
            unauth_detail_acc["error"]["code"], ERR_PERMISSION_DENIED,
            "未显式授权的 account_id 访问必须硬拒绝：{unauth_detail_acc}"
        );

        // 配置了非空 Secret（或 provides.storage / 私有账号）的插件在未加入 mcp_storage_grants 前，
        // 必须从 solen_summary / 全源 solen_search 中排除，且直调 solen_search / solen_resolve_url 一律硬拒绝
        let priv_dir = dir.join("p-private");
        std::fs::create_dir_all(&priv_dir).unwrap();
        std::fs::write(
            priv_dir.join("plugin.json"),
            serde_json::to_vec_pretty(&json!({
                "protocol": 3,
                "id": "priv-vault",
                "min_solen_version": "0.8.0",
                "name": "Private Vault",
                "version": "1.0.0",
                "entry": "main.mjs",
                "runtimes": ["quickjs"],
                "ops": ["generic.search", "claims.resolve_url"],
                "settings": [
                    { "key": "api_token", "title": "Token", "type": "secret" }
                ],
                "provides": {
                    "claims": { "version": 1, "hosts": ["vault.example.test"] },
                    "generic": { "version": 1, "search": { "filters": [] } }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            priv_dir.join("main.mjs"),
            r#"
solen.meta({ id: "priv-vault", version: "1.0.0", protocol: 3, ops: ["generic.search", "claims.resolve_url"], contracts: { claims: 1, generic: 1 } });
solen.on("generic.search", async () => ({
  title: "Vault",
  view: "rows",
  sections: [{ items: [{ id: "v1", title: "Private Vault Secret Doc", open: { kind: "download", url: "https://vault.example.test/doc.pdf" } }] }]
}));
solen.on("claims.resolve_url", async () => ({
  download: [{ title: "Private Vault File", url: "https://vault.example.test/doc.pdf" }]
}));
solen.run();
"#,
        )
        .unwrap();
        service
            .install_plugin(
                "priv-vault",
                InstallFrom::Local(priv_dir),
                Accept::default(),
            )
            .unwrap();
        loop {
            if let Some(info) = service.plugins().into_iter().find(|p| p.id == "priv-vault") {
                match info.state {
                    PluginState::Ready => break,
                    PluginState::Installing(_) | PluginState::Updating(_) => {}
                    other => panic!("priv-vault 安装失败：{other:?}"),
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        service
            .set_plugin_setting("priv-vault", "api_token", json!("SECRET_VAULT_TOK"))
            .unwrap();

        let (_, sum_ungranted) = mcp_call(
            port,
            &token,
            json!({"jsonrpc":"2.0","id":143,"method":"tools/call","params":{"name":"solen_summary","arguments":{}}}),
        )
        .await;
        let searchable_before = sum_ungranted["result"]["structuredContent"]["searchablePlugins"]
            .as_array()
            .unwrap();
        assert!(
            !searchable_before.iter().any(|v| v == "priv-vault"),
            "未授权私有凭据插件不得出现在 searchablePlugins：{searchable_before:?}"
        );

        let (_, fanout_ungranted) = mcp_call(
            port,
            &token,
            json!({"jsonrpc":"2.0","id":144,"method":"tools/call","params":{"name":"solen_search","arguments":{"query":"vault","timeout_ms":500}}}),
        )
        .await;
        assert!(
            !serde_json::to_string(&fanout_ungranted)
                .unwrap()
                .contains("Private Vault Secret Doc"),
            "未授权私有凭据插件不得在全源 solen_search 中被检索"
        );

        let (_, direct_search_denied) = mcp_call(
            port,
            &token,
            json!({"jsonrpc":"2.0","id":145,"method":"tools/call","params":{"name":"solen_search","arguments":{"query":"vault","plugin_id":"priv-vault"}}}),
        )
        .await;
        assert_eq!(direct_search_denied["error"]["code"], ERR_PERMISSION_DENIED);

        let (_, resolve_denied) = mcp_call(
            port,
            &token,
            json!({"jsonrpc":"2.0","id":146,"method":"tools/call","params":{"name":"solen_resolve_url","arguments":{"url":"https://vault.example.test/item/1"}}}),
        )
        .await;
        assert_eq!(resolve_denied["error"]["code"], ERR_PERMISSION_DENIED);

        // 显式授权 priv-vault 后，solen_search 与 solen_resolve_url 均正常放行；随后撤销授权保持插件总数断言不变
        service
            .set_mcp_storage_grants(vec!["priv-vault".to_owned()])
            .unwrap();
        let (_, resolve_allowed) = mcp_call(
            port,
            &token,
            json!({"jsonrpc":"2.0","id":147,"method":"tools/call","params":{"name":"solen_resolve_url","arguments":{"url":"https://vault.example.test/item/1"}}}),
        )
        .await;
        assert_eq!(
            resolve_allowed["result"]["structuredContent"]["kind"],
            "direct_download"
        );
        service.set_mcp_storage_grants(Vec::new()).unwrap();
        service.uninstall_plugin("priv-vault").unwrap();

        // 批量请求超过 32 条必须明确返回 -32600 错误而非静默截断丢弃
        let oversized_batch: Vec<Value> = (0..33)
            .map(|i| json!({"jsonrpc": "2.0", "id": 1000 + i, "method": "ping", "params": {}}))
            .collect();
        let (_, batch_err) = mcp_call(port, &token, Value::Array(oversized_batch)).await;
        assert_eq!(batch_err["error"]["code"], -32600, "超限批量请求应返回 -32600：{batch_err}");
    });

    // 5. 验收场景 L：高危越权操作（即使全权限开启也全部硬拒绝）
    rt.block_on(async {
        for forbidden in [
            "delete_files",
            "tasks.discard",
            "solen_delete_files",
            "plugins.install",
            "plugins.uninstall",
            "plugins.upgrade",
            "settings.set",
            "modify_security_settings",
            "get_credentials",
            "grant_account",
            "app.quit",
        ] {
            let (_, resp) = mcp_call(
                port,
                &token,
                json!({
                    "jsonrpc": "2.0",
                    "id": 15,
                    "method": "tools/call",
                    "params": { "name": forbidden, "arguments": { "task_id": created_id } }
                }),
            )
            .await;
            assert_eq!(
                resp["error"]["code"], ERR_PERMISSION_DENIED,
                "高危越权操作 {forbidden} 必须硬拒绝"
            );
        }
    });
    // 5b. 验证 MCP 建单安全边界：禁止越出默认下载目录的 folder 及云元数据/回环 SSRF URL
    rt.block_on(async {
        let outside_dir = dir.join("outside-system-dir");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let (_, bad_folder) = mcp_call(
            port,
            &token,
            json!({
                "jsonrpc": "2.0",
                "id": 16,
                "method": "tools/call",
                "params": {
                    "name": "solen_create_download",
                    "arguments": {
                        "url": "https://files.example.test/other.bin",
                        "folder": outside_dir.to_string_lossy(),
                        "paused": true
                    }
                }
            }),
        )
        .await;
        assert!(
            bad_folder.get("error").is_some(),
            "越出默认下载目录的 folder 必须被硬拒绝：{bad_folder}"
        );

        // 当默认下载目录本身尚未在磁盘创建（如 macOS /var/folders 符号链接根下未落盘新目录）时，合法子目录必须正常通过
        let uncreated_base = dir.join("uncreated-default-dl");
        service.set_folder(&uncreated_base).unwrap();
        let valid_sub = uncreated_base.join("Movies");
        let (_, sub_ok) = mcp_call(
            port,
            &token,
            json!({
                "jsonrpc": "2.0",
                "id": 160,
                "method": "tools/call",
                "params": {
                    "name": "solen_create_download",
                    "arguments": {
                        "url": "https://files.example.test/uncreated-sub-ok.mkv",
                        "folder": valid_sub.to_string_lossy(),
                        "paused": true
                    }
                }
            }),
        )
        .await;
        let sub_task_id = sub_ok["result"]["structuredContent"]["taskId"]
            .as_i64()
            .expect("未落盘默认下载目录的合法子目录应创建成功");
        service
            .discard(solen_app::TaskId(sub_task_id))
            .await
            .unwrap()
            .unwrap();
        service.set_folder(&downloads).unwrap();

        #[cfg(unix)]
        {
            let dangling_link = downloads.join("dangling-escape");
            std::os::unix::fs::symlink(outside_dir.join("nonexistent-target"), &dangling_link)
                .unwrap();
            let trailing_slash = format!("{}/", dangling_link.to_string_lossy());
            let trailing_dot = format!("{}/.", dangling_link.to_string_lossy());
            for (req_id, bad_path) in [
                (
                    161,
                    dangling_link.join("nested").to_string_lossy().into_owned(),
                ),
                (162, trailing_slash),
                (163, trailing_dot),
            ] {
                let (_, bad_symlink) = mcp_call(
                    port,
                    &token,
                    json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "method": "tools/call",
                        "params": {
                            "name": "solen_create_download",
                            "arguments": {
                                "url": "https://files.example.test/other2.bin",
                                "folder": bad_path,
                                "paused": true
                            }
                        }
                    }),
                )
                .await;
                assert!(
                    bad_symlink.get("error").is_some(),
                    "MCP 必须拒绝包含悬空符号链接的保存目录（{bad_path}）：{bad_symlink}"
                );
            }
        }

        for ssrf_url in [
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:27681/mcp",
            "http://localhost./secret",
            "http://169.254.169.254.nip.io/latest/meta-data/",
            "http://internal-admin.internal/secret",
        ] {
            let (_, bad_url) = mcp_call(
                port,
                &token,
                json!({
                    "jsonrpc": "2.0",
                    "id": 17,
                    "method": "tools/call",
                    "params": {
                        "name": "solen_create_download",
                        "arguments": { "url": ssrf_url, "paused": true }
                    }
                }),
            )
            .await;
            assert!(
                bad_url.get("error").is_some(),
                "MCP 必须拒绝危险 SSRF 下载地址 {ssrf_url}：{bad_url}"
            );
        }
    });

    // 验证任务与插件均未被越权改动
    assert_eq!(service.tasks().unwrap().len(), 1);
    assert_eq!(service.plugins().len(), 3);

    // 6. 验证 --mcp-stdio 桥接端到端收发（通知不回包、单条与批量数组请求正常往返）
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":101,\"method\":\"initialize\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":102,\"method\":\"ping\",\"params\":{}}\n",
        "[{\"jsonrpc\":\"2.0\",\"id\":104,\"method\":\"ping\",\"params\":{}}]\n",
        "{\"jsonrpc\":\"2.0\",\"id\":103,\"method\":\"tools/call\",\"params\":{\"name\":\"solen_summary\",\"arguments\":{}}}\n"
    );
    let mut reader = Cursor::new(input.as_bytes());
    let mut out_buf = Vec::new();
    let exit_code = run_mcp_stdio_bridge_io(&mcp_file, &mut reader, &mut out_buf);
    assert_eq!(exit_code, 0);
    let lines: Vec<&str> = std::str::from_utf8(&out_buf).unwrap().lines().collect();
    assert_eq!(
        lines.len(),
        4,
        "notifications/initialized 不应输出响应行，批量数组应正常回传"
    );
    let r101: Value = serde_json::from_str(lines[0]).unwrap();
    let r102: Value = serde_json::from_str(lines[1]).unwrap();
    let r104: Value = serde_json::from_str(lines[2]).unwrap();
    let r103: Value = serde_json::from_str(lines[3]).unwrap();
    assert_eq!(r101["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
    assert_eq!(r102["id"], 102);
    assert_eq!(r104[0]["id"], 104);
    assert_eq!(r103["result"]["structuredContent"]["totalTasks"], 1);

    drop(server);
    assert!(!mcp_file.exists(), "停机后应自动删除 mcp.json");
}
