//! 诊断包导出、物理路径排除与金丝雀凭据零残留硬验收集成测试。
//!
//! 向全部敏感通道注入唯一可识别的金丝雀凭据：
//! - 带账密 HTTP / BT SOCKS5 代理；
//! - 控制协议令牌（数据库 + `control.json`）与 `browser-bridge.json`；
//! - PikPak 账号与令牌（`cloud_account`）；
//! - 浏览器私密窗口内存请求头（`ephemeral_headers`）；
//! - cURL 请求头与预签名敏感 URL（触发真实 403 失败进入 `failures.json`）；
//! - 插件 `secret` 设置项、`plugin_account` 原文字段（`account_id`、`name`、`handle`、`detail`）；
//! - 物理排除目录内的假会话/暂存/核验文件（`installed/<id>/data/accounts/acct-.../td.binlog`、
//!   `cache/**`、`verified/**`、`staging/**`）及指向它们的符号链接逃逸；
//! - 含 Bearer / Cookie / 令牌的内存日志、磁盘应用日志与未脱敏崩溃日志。
//!
//! 导出 `.zip` 后逐条目解压断言：全部结构化字段正确，且**零金丝雀明文残存、零排除目录文件名或内容混入**。

use std::collections::{BTreeMap, HashMap};
use std::io::Read as _;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use axum::routing::{any, get};
use hs_m3u8_core::{Proxy, Url};
use serde_json::{Value, json};
use solen_app::plugin::{Bundle, Bundled};
use solen_app::{
    Accept, BrowserKind, BrowserSubmission, DiagnosticsContext, Event, Events, GitHub, InstallFrom,
    PluginConfig, PluginState, RendererSummary, Service, Status, Store, TaskId, TorrentNetwork,
};
use tokio::runtime::Runtime;
use zip::ZipArchive;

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

fn temp_dir(name: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "solen-diag-canary-{name}-{}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_mock_plugin(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let manifest = json!({
        "id": "canary-v2",
        "name": "Canary Plugin",
        "version": "1.0.0",
        "protocol": 2,
        "min_solen_version": "0.7.0",
        "runtimes": ["python"],
        "entry": "main.py",
        "ops": ["resolve", "login", "logout"],
        "session": { "mode": "multiplex", "scope": "account" },
        "ui": { "version": 1 },
        "permissions": [],
        "claims": [{ "hosts": ["canary-plugin.example.test"] }],
        "settings": [
            { "key": "api_secret", "title": "API Secret", "type": "secret" },
            { "key": "api_token", "title": "Legacy Token", "type": "string", "default": "" },
            { "key": "endpoint", "title": "Endpoint", "type": "string", "default": "https://canary-plugin.example.test" }
        ]
    });
    std::fs::write(
        dir.join("plugin.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let script = r#"from pathlib import Path
from solen_plugin import Plugin

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))

@plugin.on_hello
def _hello(hello):
    return None

@plugin.op("resolve")
def _resolve(req, ctx):
    return {"kind": "media", "title": "demo", "extractor": "canary", "id": "1", "formats": []}

@plugin.op("login")
def _login(req, ctx):
    return {"status": "done", "account": {"id": "stub", "name": "stub"}}

@plugin.op("logout")
def _logout(req, ctx):
    return {}

if __name__ == "__main__":
    plugin.run()
"#;
    std::fs::write(dir.join("main.py"), script).unwrap();
}

fn wait_plugin_ready(rt: &Runtime, service: &Service, events: &mut Events, id: &str) {
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(info) = service.plugins().into_iter().find(|p| p.id == id) {
                    match info.state {
                        PluginState::Ready => return,
                        PluginState::Installing(_) | PluginState::Updating(_) => {}
                        other => panic!("插件 {id} 安装失败：{other:?}"),
                    }
                }
                if events.recv().await.is_none() {
                    panic!("事件流提前关闭");
                }
            }
        })
        .await
        .expect("等待插件就绪超时");
    });
}

async fn wait_task_failed(service: &Service, events: &mut Events, id: TaskId) -> Status {
    if let Ok(task) = service.task(id)
        && matches!(task.status, Status::Failed(_))
    {
        return task.status;
    }
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(event) = events.recv().await {
            if let Event::Ended {
                id: ended, status, ..
            } = event
                && ended == id
            {
                return status;
            }
            if let Ok(task) = service.task(id)
                && matches!(task.status, Status::Failed(_))
            {
                return task.status;
            }
        }
        panic!("事件流提前关闭");
    })
    .await;
    match result {
        Ok(status) => status,
        Err(_) => panic!(
            "等待任务 {id} 失败超时，当前任务状态：{:?}",
            service.task(id)
        ),
    }
}

#[test]
fn diagnostics_export_strips_all_canaries_and_excludes_sensitive_paths() {
    let root = temp_dir("full");
    let data_dir = root.join("data");
    let downloads = root.join("downloads");
    let plugin_src = root.join("plugin-src");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&downloads).unwrap();
    write_mock_plugin(&plugin_src);

    let rt = Runtime::new().unwrap();
    let (addr, server_handle) = rt.block_on(async {
        let app = axum::Router::new()
            .route(
                "/index-v2.json",
                get(|| async {
                    (
                        StatusCode::OK,
                        r#"{"version":2,"repository":"solen-app/plugins","plugins":[]}"#,
                    )
                }),
            )
            .fallback(any(|| async { StatusCode::FORBIDDEN }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, handle)
    });

    let db_path = data_dir.join("tasks.sqlite");
    let plugins_root = data_dir.join("plugins");

    let (service, mut events) = Service::new(
        Store::open(&db_path).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: plugins_root.clone(),
            bundle: Some(runtime_bundle()),
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse(&format!("http://{addr}/index-v2.json")).unwrap(),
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
            host_compat: solen_plugin::HostCompat::current(),
        },
    )
    .unwrap();
    // 先直连安装插件与触发本地 403 任务，之后再写入带账密的代理设置
    service.set_proxy(&Proxy::Direct).unwrap();

    // 1. 安装协议 2 插件并注入 secret 设置项
    let inspection = rt
        .block_on(service.inspect_plugin(InstallFrom::Local(plugin_src.clone())))
        .unwrap()
        .unwrap();
    service
        .install_plugin(
            "canary-v2",
            InstallFrom::Local(plugin_src),
            Accept {
                permissions: inspection.permissions,
                sites: BTreeMap::new(),
            },
        )
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "canary-v2");
    service
        .set_plugin_setting(
            "canary-v2",
            "api_secret",
            json!("CANARY_PLUGIN_SECRET_VALUE_881"),
        )
        .unwrap();
    service
        .set_plugin_setting(
            "canary-v2",
            "api_token",
            json!("CANARY_PLUGIN_STRING_SENSITIVE_60"),
        )
        .unwrap();

    // 2. 注入带 cURL 凭据与预签名查询参数的任务（命中本地 403 失败进入 failures.json）
    let presigned_url = format!(
        "http://{addr}/protected/video.mp4?id=99&X-Amz-Signature=CANARY_AMZ_SIG_1&X-Amz-Credential=CANARY_AMZ_CRED_2&token=CANARY_URL_TOKEN_3&sig=CANARY_URL_SIG_4&hdnts=exp=1~hmac=CANARY_HDNTS_5&Policy=CANARY_POLICY_6&Key-Pair-Id=CANARY_KPID_7&access_token=CANARY_ACCESS_TOK_8&password=CANARY_URL_PASS_9&secret=CANARY_URL_SECRET_10&auth=CANARY_URL_AUTH_11&key=CANARY_URL_KEY_12"
    );
    let curl_cmd = format!(
        "curl '{presigned_url}' -H 'Cookie: sid=CANARY_CURL_COOKIE_13' -H 'Authorization: Bearer CANARY_CURL_BEARER_14' -u 'CANARY_CURL_USER_15:CANARY_CURL_PASS_16'"
    );
    let pasted = rt
        .block_on(service.paste(&curl_cmd, &downloads, 1_700_000_001))
        .unwrap();
    let failed_curl_task = pasted.into_iter().next().unwrap().unwrap();
    let status = rt.block_on(wait_task_failed(&service, &mut events, failed_curl_task.id));
    assert!(matches!(status, Status::Failed(_)), "{status:?}");

    // 3. 注入私密/无痕窗口内存敏感头任务（同样命中 403 失败）
    let incognito_url = Url::parse(&format!(
        "http://{addr}/incognito/doc.bin?token=CANARY_INCOGNITO_URL_TOK_17"
    ))
    .unwrap();
    let incog_task = rt
        .block_on(
            service.add_from_browser(
                BrowserSubmission {
                    browser: BrowserKind::Chrome,
                    url: incognito_url,
                    headers: vec![
                        (
                            "Cookie".to_owned(),
                            "sid=CANARY_INCOGNITO_COOKIE_18".to_owned(),
                        ),
                        (
                            "Authorization".to_owned(),
                            "Bearer CANARY_INCOGNITO_BEARER_19".to_owned(),
                        ),
                    ],
                    cookies: Vec::new(),
                    folder: downloads.clone(),
                    source_page: Some(
                        Url::parse(
                            "https://private.example.test/watch?signature=CANARY_PAGE_SIG_20",
                        )
                        .unwrap(),
                    ),
                    filename: Some("CANARY_PRIVATE_FILENAME_21.bin".to_owned()),
                    incognito: true,
                    auto_categorize: false,
                },
                1_700_000_002,
            ),
        )
        .unwrap()
        .unwrap();
    let incog_status = rt.block_on(wait_task_failed(&service, &mut events, incog_task.id));
    assert!(
        matches!(incog_status, Status::Failed(_)),
        "{incog_status:?}"
    );

    // 4. 设置带账密的 HTTP 代理、BT SOCKS5 代理与控制协议令牌
    service
        .set_proxy(&Proxy::Url(
            Url::parse("http://CANARY_PROXY_USER_22:CANARY_PROXY_PASS_23@127.0.0.1:18080").unwrap(),
        ))
        .unwrap();
    service
        .set_torrent_proxy(Some(
            Url::parse("socks5h://CANARY_BT_USER_24:CANARY_BT_PASS_25@127.0.0.1:11080").unwrap(),
        ))
        .unwrap();
    let control_token_canary = "deadbeefcafebabe0123456789abcdef00112233445566778899aabbccddeeff";
    service.set_control_token(control_token_canary).unwrap();

    // 5. 经独立 SQLite 连接写入 PikPak 凭据与 plugin_account 原文字段（1 active + 1 expired）
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO cloud_account (provider, user_id, device_id, refresh_token, access_token, access_expires_at)
             VALUES ('pikpak', 'CANARY_PIKPAK_USER_27', 'CANARY_PIKPAK_DEVICE_28', 'CANARY_PIKPAK_REFRESH_29', 'CANARY_PIKPAK_ACCESS_30', 1800000000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO plugin_account (plugin, account_id, name, handle, detail, detail_i18n, is_default, state, logged_in_at)
             VALUES ('canary-v2', 'CANARY_ACCT_ID_ACTIVE_31', 'CANARY_ACCT_NAME_32', '@CANARY_ACCT_HANDLE_33', 'CANARY_ACCT_DETAIL_34', '{}', 1, 'active', 1700000010)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO plugin_account (plugin, account_id, name, handle, detail, detail_i18n, is_default, state, logged_in_at)
             VALUES ('canary-v2', 'CANARY_ACCT_ID_EXPIRED_35', 'CANARY_ACCT_NAME_EXP_36', '@CANARY_ACCT_HANDLE_EXP_37', 'CANARY_ACCT_DETAIL_EXP_38', '{}', 0, 'expired', 1700000020)",
            [],
        )
        .unwrap();
    }

    // 6. 写入所有受物理排除的目录与假会话文件 + 原始 control.json / browser-bridge.json
    let td_dir = plugins_root
        .join("installed/canary-v2/data/accounts/acct-0123456789abcdef0123456789abcdef");
    std::fs::create_dir_all(&td_dir).unwrap();
    let td_binlog = td_dir.join("td.binlog");
    std::fs::write(&td_binlog, b"TDLIB_RAW_CANARY_TD_BINLOG_39").unwrap();
    let cache_dir = plugins_root.join("installed/canary-v2/cache/staging/task-1");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(
        cache_dir.join("CANARY_CACHE_FILENAME_40.part"),
        b"CANARY_CACHE_CONTENT_41",
    )
    .unwrap();
    let verified_dir = plugins_root.join("installed/canary-v2/verified/task-1");
    std::fs::create_dir_all(&verified_dir).unwrap();
    std::fs::write(
        verified_dir.join("CANARY_VERIFIED_FILENAME_42.mp4"),
        b"CANARY_VERIFIED_CONTENT_43",
    )
    .unwrap();
    let staging_dir = plugins_root.join("staging");
    std::fs::create_dir_all(&staging_dir).unwrap();
    std::fs::write(
        staging_dir.join("CANARY_STAGING_FILENAME_44.zip"),
        b"CANARY_STAGING_CONTENT_45",
    )
    .unwrap();
    std::fs::write(
        data_dir.join("control.json"),
        r#"{"port":27680,"token":"CANARY_CONTROL_FILE_TOKEN_46","pid":1}"#,
    )
    .unwrap();
    std::fs::write(
        data_dir.join("browser-bridge.json"),
        r#"{"token":"CANARY_BRIDGE_TOKEN_47"}"#,
    )
    .unwrap();

    // 7. 注入含 Bearer/Cookie/令牌/转义 JSON/cURL 短选项/magnet ws/本机主目录路径的内存日志、磁盘日志、未脱敏崩溃日志与指向 td.binlog 的符号链接
    let home_canary_path = root.join("secret-home-file.txt");
    service.record_diagnostic_log(
        "http",
        &format!(
            "failed Authorization: Bearer CANARY_MEM_LOG_BEARER_48\nCookie: sid=CANARY_MEM_LOG_COOKIE_49 http://CANARY_MEM_U_50:CANARY_MEM_P_51@h/p?token=CANARY_MEM_TOK_52 curl -uCANARY_SHORT_U_61:CANARY_SHORT_P_62 -bsid=CANARY_SHORT_C_63 path={}",
            home_canary_path.display()
        ),
    );
    let logs_dir = data_dir.join("logs");
    std::fs::create_dir_all(&logs_dir).unwrap();
    std::fs::write(
        logs_dir.join("extra.log"),
        "Set-Cookie: sess=CANARY_DISK_LOG_COOKIE_53; HttpOnly\nAuthorization: Bearer CANARY_DISK_LOG_BEARER_54\nbody={\\\"access_token\\\":\\\"CANARY_ESCAPED_JSON_64\\\"}\nmagnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&ws=https%3A%2F%2FCANARY_MAGNET_U_65%3ACANARY_MAGNET_P_66%40seed.example%2Ff%3Ftoken%3DCANARY_MAGNET_TOK_67\n",
    )
    .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&td_binlog, logs_dir.join("evil-symlink.log")).unwrap();

    let crashes_dir = data_dir.join("crashes");
    std::fs::create_dir_all(&crashes_dir).unwrap();
    std::fs::write(
        crashes_dir.join("solen-crash-0000000001-000001-000.log"),
        "Solen Crash Report\nmessage: panic with Authorization: Bearer CANARY_CRASH_BEARER_55\nCookie: c=CANARY_CRASH_COOKIE_56\n{\"refresh_token\": \"CANARY_CRASH_REFRESH_57\"}\n",
    )
    .unwrap();

    // 8. 拒绝相对路径、受保护目录及经符号链接祖先目录绕过的输出路径
    assert!(
        service
            .export_diagnostics(Path::new("relative.zip"), DiagnosticsContext::default())
            .is_err()
    );
    assert!(
        service
            .export_diagnostics(&td_dir.join("bad-out.zip"), DiagnosticsContext::default())
            .is_err()
    );
    #[cfg(unix)]
    {
        let symlink_alias = root.join("symlink-to-td");
        std::os::unix::fs::symlink(&td_dir, &symlink_alias).unwrap();
        assert!(
            service
                .export_diagnostics(
                    &symlink_alias.join("nested/escaped.zip"),
                    DiagnosticsContext::default(),
                )
                .is_err()
        );
    }

    // 9. 正式导出诊断包
    let out_zip = root.join("out/diag.zip");
    let report = service
        .export_diagnostics(
            &out_zip,
            DiagnosticsContext {
                portable: Some(false),
                managed_by: None,
                renderer: Some(RendererSummary {
                    status: "gpu".to_owned(),
                    software: false,
                    detail: None,
                }),
                home_dir: Some(root.clone()),
                extra_logs: vec![
                    "extra Bearer CANARY_EXTRA_LOG_BEARER_58 Cookie: x=CANARY_EXTRA_LOG_COOKIE_59"
                        .to_owned(),
                ],
            },
        )
        .unwrap();
    assert!(out_zip.is_file());
    assert!(report.bytes > 0);
    assert_eq!(report.crash_logs, 1);
    assert_eq!(report.failed_tasks, 2);

    // 10. 逐条目解压并断言结构正确性 + 全部金丝雀零明文残留 + 零排除文件名混入
    let file = std::fs::File::open(&out_zip).unwrap();
    let mut archive = ZipArchive::new(file).unwrap();
    let mut entries_content: HashMap<String, Vec<u8>> = HashMap::new();
    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx).unwrap();
        let name = entry.name().unwrap().into_owned();
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf).unwrap();
        entries_content.insert(name, buf);
    }

    assert!(entries_content.contains_key("environment.json"));
    assert!(entries_content.contains_key("settings.json"));
    assert!(entries_content.contains_key("plugins.json"));
    assert!(entries_content.contains_key("failures.json"));
    assert!(entries_content.contains_key("logs/app.log"));
    assert!(entries_content.contains_key("logs/extra.log"));
    assert!(entries_content.contains_key("crashes/solen-crash-0000000001-000001-000.log"));
    assert!(!entries_content.contains_key("logs/evil-symlink.log"));

    let env_doc: Value = serde_json::from_slice(&entries_content["environment.json"]).unwrap();
    assert_eq!(env_doc["solenVersion"], env!("CARGO_PKG_VERSION"));
    assert!(
        !env_doc["buildCommit"]
            .as_str()
            .unwrap_or_default()
            .is_empty()
    );
    assert_eq!(env_doc["renderer"]["status"], "gpu");
    assert!(env_doc["sandbox"]["supported"].is_boolean());

    let settings_doc: Value = serde_json::from_slice(&entries_content["settings.json"]).unwrap();
    assert_eq!(settings_doc["cloudAccountConfigured"], true);
    assert!(
        settings_doc["proxy"]["url"]
            .as_str()
            .unwrap()
            .contains("<redacted>@127.0.0.1:18080")
    );
    assert!(
        settings_doc["torrentProxy"]
            .as_str()
            .unwrap()
            .contains("<redacted>@127.0.0.1:11080")
    );

    let plugins_doc: Value = serde_json::from_slice(&entries_content["plugins.json"]).unwrap();
    let plugin_entry = plugins_doc["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "canary-v2")
        .unwrap();
    assert_eq!(plugin_entry["accounts"]["active"], 1);
    assert_eq!(plugin_entry["accounts"]["expired"], 1);
    let secret_setting = plugin_entry["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == "api_secret")
        .unwrap();
    assert_eq!(secret_setting["kind"], "secret");
    assert_eq!(secret_setting["configured"], true);
    assert!(secret_setting.get("value").is_none());

    let failures_doc: Value = serde_json::from_slice(&entries_content["failures.json"]).unwrap();
    let failed_list = failures_doc["failedTasks"].as_array().unwrap();
    assert_eq!(failed_list.len(), 2);
    assert!(
        failed_list
            .iter()
            .all(|item| item["failureKind"] == "status:403" && item["httpStatus"] == 403)
    );
    assert!(failed_list.iter().any(|item| item["incognito"] == true));

    let canaries = [
        "CANARY_PLUGIN_SECRET_VALUE_881",
        "CANARY_AMZ_SIG_1",
        "CANARY_AMZ_CRED_2",
        "CANARY_URL_TOKEN_3",
        "CANARY_URL_SIG_4",
        "CANARY_HDNTS_5",
        "CANARY_POLICY_6",
        "CANARY_KPID_7",
        "CANARY_ACCESS_TOK_8",
        "CANARY_URL_PASS_9",
        "CANARY_URL_SECRET_10",
        "CANARY_URL_AUTH_11",
        "CANARY_URL_KEY_12",
        "CANARY_CURL_COOKIE_13",
        "CANARY_CURL_BEARER_14",
        "CANARY_CURL_USER_15",
        "CANARY_CURL_PASS_16",
        "CANARY_INCOGNITO_URL_TOK_17",
        "CANARY_INCOGNITO_COOKIE_18",
        "CANARY_INCOGNITO_BEARER_19",
        "CANARY_PAGE_SIG_20",
        "CANARY_PRIVATE_FILENAME_21",
        "CANARY_PROXY_USER_22",
        "CANARY_PROXY_PASS_23",
        "CANARY_BT_USER_24",
        "CANARY_BT_PASS_25",
        "deadbeefcafebabe0123456789abcdef00112233445566778899aabbccddeeff",
        "CANARY_PIKPAK_USER_27",
        "CANARY_PIKPAK_DEVICE_28",
        "CANARY_PIKPAK_REFRESH_29",
        "CANARY_PIKPAK_ACCESS_30",
        "CANARY_ACCT_ID_ACTIVE_31",
        "CANARY_ACCT_NAME_32",
        "CANARY_ACCT_HANDLE_33",
        "CANARY_ACCT_DETAIL_34",
        "CANARY_ACCT_ID_EXPIRED_35",
        "CANARY_ACCT_NAME_EXP_36",
        "CANARY_ACCT_HANDLE_EXP_37",
        "CANARY_ACCT_DETAIL_EXP_38",
        "CANARY_TD_BINLOG_39",
        "CANARY_CACHE_FILENAME_40",
        "CANARY_CACHE_CONTENT_41",
        "CANARY_VERIFIED_FILENAME_42",
        "CANARY_VERIFIED_CONTENT_43",
        "CANARY_STAGING_FILENAME_44",
        "CANARY_STAGING_CONTENT_45",
        "CANARY_CONTROL_FILE_TOKEN_46",
        "CANARY_BRIDGE_TOKEN_47",
        "CANARY_MEM_LOG_BEARER_48",
        "CANARY_MEM_LOG_COOKIE_49",
        "CANARY_MEM_U_50",
        "CANARY_MEM_P_51",
        "CANARY_MEM_TOK_52",
        "CANARY_DISK_LOG_COOKIE_53",
        "CANARY_DISK_LOG_BEARER_54",
        "CANARY_CRASH_BEARER_55",
        "CANARY_CRASH_COOKIE_56",
        "CANARY_CRASH_REFRESH_57",
        "CANARY_EXTRA_LOG_BEARER_58",
        "CANARY_EXTRA_LOG_COOKIE_59",
        "CANARY_PLUGIN_STRING_SENSITIVE_60",
        "CANARY_SHORT_U_61",
        "CANARY_SHORT_P_62",
        "CANARY_SHORT_C_63",
        "CANARY_ESCAPED_JSON_64",
        "CANARY_MAGNET_U_65",
        "CANARY_MAGNET_P_66",
        "CANARY_MAGNET_TOK_67",
        "td.binlog",
        "acct-0123456789abcdef0123456789abcdef",
        "tasks.sqlite",
        "control.json",
        "browser-bridge.json",
    ];

    let root_str = root.to_string_lossy();
    for (entry_name, bytes) in &entries_content {
        assert!(
            !bytes
                .windows(root_str.len())
                .any(|w| w == root_str.as_bytes()),
            "归档条目 {entry_name} 泄露了本地用户主目录路径 {root_str}：\n{}",
            String::from_utf8_lossy(bytes)
        );
        for needle in canaries {
            assert!(
                !entry_name.contains(needle),
                "归档条目名 {entry_name} 泄露了敏感标识 {needle}"
            );
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                "归档条目 {entry_name} 内容泄露了金丝雀明文 {needle}：\n{}",
                String::from_utf8_lossy(bytes)
            );
        }
    }

    server_handle.abort();
    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

fn contains_cjk(text: &str) -> bool {
    text.chars()
        .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c))
}

#[test]
fn diagnostics_export_uses_english_for_http_404_and_network_failures() {
    let root = temp_dir("english-logs");
    let data_dir = root.join("data");
    let downloads = root.join("downloads");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&downloads).unwrap();

    let rt = Runtime::new().unwrap();
    let (addr, server_handle) = rt.block_on(async {
        let app = axum::Router::new()
            .route(
                "/redirect-loop-082.mp4",
                any(|| async { axum::response::Redirect::temporary("/redirect-loop-082.mp4") }),
            )
            .fallback(any(|| async { StatusCode::NOT_FOUND }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        (addr, handle)
    });

    let db_path = data_dir.join("tasks.sqlite");
    let plugins_root = data_dir.join("plugins");
    let (service, mut events) = Service::new(
        Store::open(&db_path).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: plugins_root,
            bundle: None,
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse(&format!("http://{addr}/index-v2.json")).unwrap(),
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
            host_compat: solen_plugin::HostCompat::current(),
        },
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();

    // 触发 HTTP 404 与网络连接被拒两个失败任务，并注入一个含中文 reason 的事件验证日志净化
    let missing_url = format!("http://{addr}/this-file-does-not-exist-082.mp4");
    let task_404 = rt
        .block_on(service.paste(&missing_url, &downloads, 1000))
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
    let status_404 = rt.block_on(wait_task_failed(&service, &mut events, task_404.id));
    assert!(matches!(status_404, Status::Failed(_)));

    let net_url = format!("http://{addr}/redirect-loop-082.mp4");
    let task_net = rt
        .block_on(service.paste(&net_url, &downloads, 1001))
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
    let status_net = rt.block_on(wait_task_failed(&service, &mut events, task_net.id));
    assert!(matches!(status_net, Status::Failed(_)), "{status_net:?}");

    service.notify_browser_handoff_failed(
        solen_app::BrowserKind::Chrome,
        "内部中文交接错误".to_owned(),
    );

    let out_zip = root.join("out/diag-english.zip");
    let report = service
        .export_diagnostics(
            &out_zip,
            DiagnosticsContext {
                home_dir: Some(root.clone()),
                ..DiagnosticsContext::default()
            },
        )
        .unwrap();
    assert_eq!(report.failed_tasks, 2);

    let file = std::fs::File::open(&out_zip).unwrap();
    let mut archive = ZipArchive::new(file).unwrap();
    let mut app_log = String::new();
    let mut failures_raw = String::new();
    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx).unwrap();
        let name = entry.name().unwrap().into_owned();
        if name == "logs/app.log" {
            entry.read_to_string(&mut app_log).unwrap();
        } else if name == "failures.json" {
            entry.read_to_string(&mut failures_raw).unwrap();
        }
    }

    assert!(
        !contains_cjk(&app_log),
        "logs/app.log 不应包含简体中文字符：\n{app_log}"
    );
    assert!(
        app_log.contains("404") && app_log.contains("task.failed"),
        "logs/app.log 应记录英文 404 任务失败日志：\n{app_log}"
    );
    assert!(
        app_log.contains("handoff-failed"),
        "logs/app.log 应保留英文事件回退码：\n{app_log}"
    );
    assert!(
        !contains_cjk(&failures_raw),
        "failures.json 不应包含简体中文字符：\n{failures_raw}"
    );

    let failures_doc: Value = serde_json::from_str(&failures_raw).unwrap();
    let failed_list = failures_doc["failedTasks"].as_array().unwrap();
    assert_eq!(failed_list.len(), 2);
    let err_404 = failed_list
        .iter()
        .find(|item| item["httpStatus"] == 404)
        .expect("failures.json 应包含 404 任务")["error"]
        .as_str()
        .unwrap();
    assert!(
        err_404.contains("404"),
        "404 任务错误摘要应保留英文状态信息：{err_404}"
    );

    server_handle.abort();
    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}
