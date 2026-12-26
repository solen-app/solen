//! `provides.postprocess`（协议第 3 版）清单解析、参数校验、只读输入保护、`.solen-pp-tmp-*` 沙盒写出与逃逸拦截集成测试。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use solen_plugin::{
    HostCompat, LoadedPlugin, Manifest, PROTOCOL_V3, PluginError, PostprocessProgress,
    PostprocessRunRequest, Runner, RunnerConfig, RuntimeKind, SlotGateRegistry,
};
use tokio_util::sync::CancellationToken;

fn workspace_root() -> PathBuf {
    if let Some(override_dir) = std::env::var_os("SOLEN_TEST_WORKSPACE") {
        return PathBuf::from(override_dir);
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn find_python() -> PathBuf {
    if let Some(override_py) = std::env::var_os("SOLEN_TEST_PYTHON") {
        let p = PathBuf::from(override_py);
        assert!(p.is_file(), "SOLEN_TEST_PYTHON 不存在：{}", p.display());
        return p;
    }
    let venv = workspace_root().join(".venv");
    let candidate = if cfg!(windows) {
        venv.join("Scripts/python.exe")
    } else {
        venv.join("bin/python")
    };
    assert!(
        candidate.is_file(),
        "缺少 {}，请先运行 uv sync",
        candidate.display()
    );
    candidate
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "solen-pp-test-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_test_postprocess_plugin(dir: &Path) {
    let manifest = r#"{
        "protocol": 3,
        "min_solen_version": "0.7.12",
        "id": "demo-pp",
        "name": "Demo Postprocess",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["postprocess.run"],
        "provides": {
            "postprocess": {
                "version": 1,
                "actions": [
                    {
                        "id": "tag-copy",
                        "title": "标记拷贝",
                        "title_i18n": { "en": "Tag Copy" },
                        "description": "读取只读输入并在临时沙盒目录生成带后缀的新文件",
                        "badge": "测试处理器",
                        "input_kinds": ["video", "any"],
                        "extensions": ["mp4", "mkv", "bin"],
                        "mime_types": ["video/", "application/octet-stream"],
                        "lossless": true,
                        "output_ext": "mp4",
                        "params": [
                            {
                                "type": "select",
                                "key": "mode",
                                "label": "模式",
                                "options": [
                                    { "value": "fast", "label": "快速" },
                                    { "value": "deep", "label": "深度" }
                                ],
                                "default": "fast"
                            },
                            {
                                "type": "bool",
                                "key": "keep_meta",
                                "label": "保留元数据",
                                "default": true
                            },
                            {
                                "type": "int",
                                "key": "passes",
                                "label": "轮次",
                                "default": 1,
                                "min": 1,
                                "max": 4
                            },
                            {
                                "type": "string",
                                "key": "behavior",
                                "label": "测试行为",
                                "default": "normal"
                            }
                        ]
                    }
                ]
            }
        }
    }"#;
    std::fs::write(dir.join("plugin.json"), manifest).unwrap();

    let script = r#"import os
from pathlib import Path
from solen_plugin import Plugin, PluginError, postprocess_output

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))


@plugin.op("postprocess.run")
def run_pp(ctx, req):
    action = req["action"]
    src = Path(req["input"])
    out_dir = Path(req["output_dir"])
    params = req.get("params") or {}
    behavior = params.get("behavior", "normal")

    if behavior == "try_mutate_source":
        try:
            with src.open("ab") as fh:
                fh.write(b"MUTATED")
            return postprocess_output("unexpected.mp4")
        except PermissionError as exc:
            raise PluginError("disk", f"readonly-enforced:{exc}")

    if behavior == "try_write_source_dir":
        sibling = src.parent / "evil_sibling.txt"
        try:
            sibling.write_text("evil", encoding="utf-8")
            return postprocess_output("unexpected.mp4")
        except PermissionError as exc:
            raise PluginError("disk", f"source-dir-blocked:{exc}")

    if behavior == "path_traversal":
        return postprocess_output("../escaped.mp4")

    if behavior == "symlink_escape":
        link_path = out_dir / "link.mp4"
        os.symlink(src, link_path)
        return postprocess_output(link_path.name)

    if behavior == "empty_output":
        empty_path = out_dir / "empty.mp4"
        empty_path.write_bytes(b"")
        return postprocess_output(empty_path.name)

    if behavior == "fail_after_writing":
        (out_dir / "partial.tmp").write_bytes(b"partial-bytes")
        raise PluginError("other", "simulated failure")

    ctx.stage("processing")
    ctx.progress_percent(40.0, "halfway")
    data = src.read_bytes()
    tag = f"|action={action}|mode={params.get('mode')}|passes={params.get('passes')}".encode("utf-8")
    out_file = out_dir / "result.mp4"
    out_file.write_bytes(data + tag)
    ctx.progress_percent(100.0, "done")
    return postprocess_output(out_file.name, warnings=["ok-warn"], summary="done-ok")


if __name__ == "__main__":
    plugin.run()
"#;
    std::fs::write(dir.join("main.py"), script).unwrap();
}

#[test]
fn postprocess_manifest_validates_params_and_requires_op() {
    let missing_op = r#"{
        "protocol": 3,
        "min_solen_version": "0.7.12",
        "id": "bad-pp",
        "name": "Bad",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "provides": {
            "postprocess": {
                "version": 1,
                "actions": [{ "id": "a1", "title": "A1" }]
            }
        }
    }"#;
    assert!(Manifest::parse_json_for_host(missing_op, &HostCompat::current()).is_err());

    let unsafe_ext = r#"{
        "protocol": 3,
        "min_solen_version": "0.7.12",
        "id": "bad-ext",
        "name": "BadExt",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["postprocess.run"],
        "provides": {
            "postprocess": {
                "version": 1,
                "actions": [{ "id": "a1", "title": "A1", "output_ext": "sh" }]
            }
        }
    }"#;
    assert!(Manifest::parse_json_for_host(unsafe_ext, &HostCompat::current()).is_err());

    let root = temp_dir("manifest");
    write_test_postprocess_plugin(&root);
    let loaded = LoadedPlugin::load_for_host(&root, &HostCompat::current()).unwrap();
    assert_eq!(loaded.manifest.protocol, PROTOCOL_V3);
    let pp = loaded
        .manifest
        .provides
        .as_ref()
        .unwrap()
        .postprocess
        .as_ref()
        .unwrap();
    let act = pp.action("tag-copy").unwrap();
    assert!(act.lossless);

    // 默认参数补齐
    let norm = act.validate_and_normalize_params(&BTreeMap::new()).unwrap();
    assert_eq!(norm.get("mode"), Some(&json!("fast")));
    assert_eq!(norm.get("keep_meta"), Some(&json!(true)));
    assert_eq!(norm.get("passes"), Some(&json!(1)));

    // 越界 / 未知键必须拒绝
    let mut bad_range = BTreeMap::new();
    bad_range.insert("passes".to_owned(), json!(99));
    assert!(act.validate_and_normalize_params(&bad_range).is_err());

    let mut bad_key = BTreeMap::new();
    bad_key.insert("unknown_key".to_owned(), json!(1));
    assert!(act.validate_and_normalize_params(&bad_key).is_err());

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn postprocess_runner_enforces_readonly_source_sandbox_and_temp_cleanup() {
    let root = temp_dir("run");
    let plugin_dir = root.join("plugin");
    let data_dir = root.join("data");
    let cache_dir = root.join("cache");
    let sdk_dir = root.join("sdk");
    let source_dir = root.join("downloads");
    for d in [&plugin_dir, &data_dir, &cache_dir, &sdk_dir, &source_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    write_test_postprocess_plugin(&plugin_dir);
    let loaded = LoadedPlugin::load_for_host(&plugin_dir, &HostCompat::current()).unwrap();

    let source_file = source_dir.join("clip.mp4");
    let original_bytes = b"ORIGINAL-MEDIA-BYTES-0123456789";
    std::fs::write(&source_file, original_bytes).unwrap();

    let mut runtimes = BTreeMap::new();
    runtimes.insert(RuntimeKind::Python, find_python());
    let runner = Arc::new(Runner::new(RunnerConfig {
        plugin: loaded,
        runtimes,
        site_dir: None,
        data_dir,
        cache_dir: cache_dir.clone(),
        sdk_dir,
        settings: BTreeMap::new(),
        timeout: Duration::from_secs(30),
        slot_gates: Arc::new(SlotGateRegistry::new()),
        initial_proxy: String::new(),
        initial_speed_limit: None,
    }));

    let cancel = CancellationToken::new();

    // 1. 正常执行：流式进度、专属 .solen-pp-tmp-* 输出、原文件完好、Drop 后清理临时目录
    let seen_progress: Arc<Mutex<Vec<PostprocessProgress>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_progress);
    let mut params = BTreeMap::new();
    params.insert("mode".to_owned(), json!("deep"));
    params.insert("passes".to_owned(), json!(2));
    let lease = runner
        .postprocess_run(
            &PostprocessRunRequest {
                action: "tag-copy".to_owned(),
                input: source_file.clone(),
                params,
            },
            &move |p| seen_clone.lock().unwrap().push(p),
            &cancel,
        )
        .await
        .unwrap();

    let tmp_dir_path = lease.temp_dir().to_path_buf();
    assert!(
        tmp_dir_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".solen-pp-tmp-")
    );
    assert!(
        lease
            .output
            .output
            .starts_with(std::fs::canonicalize(&tmp_dir_path).unwrap())
    );
    let out_bytes = std::fs::read(&lease.output.output).unwrap();
    assert_eq!(
        out_bytes,
        b"ORIGINAL-MEDIA-BYTES-0123456789|action=tag-copy|mode=deep|passes=2"
    );
    assert_eq!(lease.output.warnings, vec!["ok-warn".to_owned()]);
    assert_eq!(lease.output.summary.as_deref(), Some("done-ok"));
    assert_eq!(std::fs::read(&source_file).unwrap(), original_bytes);
    assert!(
        seen_progress
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.permille == Some(400)),
        "应收到 40% 进度回调"
    );
    drop(lease);
    assert!(
        !tmp_dir_path.exists(),
        "释放 PostprocessRunLease 后必须彻底删除 .solen-pp-tmp-* 临时目录"
    );

    // 2. 尝试篡改源文件：在沙盒下被 OS 拒绝写，且即便无沙盒也被双检拦截，原文件分毫未改
    let mut mutate_params = BTreeMap::new();
    mutate_params.insert("behavior".to_owned(), json!("try_mutate_source"));
    let err = runner
        .postprocess_run(
            &PostprocessRunRequest {
                action: "tag-copy".to_owned(),
                input: source_file.clone(),
                params: mutate_params,
            },
            &|_| {},
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, PluginError::Disk(_) | PluginError::Crashed(_)),
        "意外错误类型：{err:?}"
    );
    assert_eq!(std::fs::read(&source_file).unwrap(), original_bytes);

    // 3. 尝试向源下载目录写旁路文件：在启用 OS 沙盒的平台必须被拦截
    if runner.isolation().is_isolated() {
        let mut sibling_params = BTreeMap::new();
        sibling_params.insert("behavior".to_owned(), json!("try_write_source_dir"));
        let err = runner
            .postprocess_run(
                &PostprocessRunRequest {
                    action: "tag-copy".to_owned(),
                    input: source_file.clone(),
                    params: sibling_params,
                },
                &|_| {},
                &cancel,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, PluginError::Disk(_)),
            "应拒绝写源目录：{err:?}"
        );
        assert!(!source_dir.join("evil_sibling.txt").exists());
    }

    // 4. 路径穿越 `..` 逃逸拦截
    let mut trav_params = BTreeMap::new();
    trav_params.insert("behavior".to_owned(), json!("path_traversal"));
    let err = runner
        .postprocess_run(
            &PostprocessRunRequest {
                action: "tag-copy".to_owned(),
                input: source_file.clone(),
                params: trav_params,
            },
            &|_| {},
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, PluginError::Crashed(_)),
        "应拦截路径穿越：{err:?}"
    );

    // 5. 符号链接逃逸拦截（Windows 受限令牌沙盒会直接在创建 symlink 时以 WinError 1314 拒绝）
    let mut sym_params = BTreeMap::new();
    sym_params.insert("behavior".to_owned(), json!("symlink_escape"));
    let err = runner
        .postprocess_run(
            &PostprocessRunRequest {
                action: "tag-copy".to_owned(),
                input: source_file.clone(),
                params: sym_params,
            },
            &|_| {},
            &cancel,
        )
        .await
        .unwrap_err();
    let symlink_blocked = if cfg!(windows) {
        matches!(err, PluginError::Crashed(_))
            || matches!(&err, PluginError::Other(msg) if msg.contains("1314") || msg.to_ascii_lowercase().contains("privilege"))
    } else {
        matches!(err, PluginError::Crashed(_))
    };
    assert!(symlink_blocked, "应拦截符号链接逃逸：{err:?}");

    // 6. 空文件拒收
    let mut empty_params = BTreeMap::new();
    empty_params.insert("behavior".to_owned(), json!("empty_output"));
    let err = runner
        .postprocess_run(
            &PostprocessRunRequest {
                action: "tag-copy".to_owned(),
                input: source_file.clone(),
                params: empty_params,
            },
            &|_| {},
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, PluginError::Crashed(_)),
        "应拒收空文件：{err:?}"
    );

    // 7. 失败时临时目录彻底清理零残留
    let mut fail_params = BTreeMap::new();
    fail_params.insert("behavior".to_owned(), json!("fail_after_writing"));
    let err = runner
        .postprocess_run(
            &PostprocessRunRequest {
                action: "tag-copy".to_owned(),
                input: source_file.clone(),
                params: fail_params,
            },
            &|_| {},
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, PluginError::Other(_)),
        "应返回插件错误：{err:?}"
    );

    let pp_root = cache_dir.join("postprocess");
    let leftovers: Vec<_> = std::fs::read_dir(&pp_root)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(
        leftovers.is_empty(),
        "所有调用结束后 .solen-pp-tmp-* 必须零残留，实际残留：{leftovers:?}"
    );

    runner.stop_workers().await;
    let _ = std::fs::remove_dir_all(&root);
}
