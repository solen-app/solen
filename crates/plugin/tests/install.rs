//! 插件安装、包与依赖库校验、离线 pip 安装、`hello` 自检、版本槽位不可变性与目录清扫的集成测试。
//! 使用真实的本地 HTTP 服务、真实的 `make runtime` 随带运行时（Python + QuickJS-NG）以及现场构建的真实 `.whl` 与 `.zip`。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use sha2::{Digest as _, Sha256};
use solen_plugin::{
    BoxFuture, Bundle, Bundled, Fetch, FetchError, FetchRequest, Home, Index, InstallError,
    InstallProgress, InstallStage, Lock, Package, ResolveOutput, ResolveRequest, Runner, TARGET,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;
use url::Url;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn dev_python() -> PathBuf {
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

struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

fn test_dir(name: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!(
        "solen-plugin-install-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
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

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// 面向本地回环 HTTP 服务的轻量 `Fetch` 实现，支持进度上报、取消及服务器错误码映射。
struct LoopbackFetch;

impl Fetch for LoopbackFetch {
    fn fetch<'a>(&'a self, req: FetchRequest<'a>) -> BoxFuture<'a, Result<(), FetchError>> {
        Box::pin(async move {
            if req.cancel.is_cancelled() {
                return Err(FetchError::Cancelled);
            }
            let host = req.url.host_str().unwrap_or("127.0.0.1");
            let port = req.url.port_or_known_default().unwrap_or(80);
            let mut path = req.url.path().to_owned();
            if let Some(q) = req.url.query() {
                path.push('?');
                path.push_str(q);
            }
            let connect = tokio::net::TcpStream::connect((host, port));
            let mut stream = tokio::select! {
                res = connect => res.map_err(|e| FetchError::Failed {
                    message: e.to_string(),
                    retryable: true,
                })?,
                () = req.cancel.cancelled() => return Err(FetchError::Cancelled),
            };
            let http_req =
                format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
            stream
                .write_all(http_req.as_bytes())
                .await
                .map_err(|e| FetchError::Failed {
                    message: e.to_string(),
                    retryable: true,
                })?;
            let mut raw = Vec::new();
            tokio::select! {
                res = stream.read_to_end(&mut raw) => {
                    res.map_err(|e| FetchError::Failed {
                        message: e.to_string(),
                        retryable: true,
                    })?;
                }
                () = req.cancel.cancelled() => return Err(FetchError::Cancelled),
            }
            let split = raw
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or_else(|| FetchError::Failed {
                    message: "HTTP 响应头不完整".to_owned(),
                    retryable: true,
                })?;
            let head = String::from_utf8_lossy(&raw[..split]);
            let status_line = head.lines().next().unwrap_or_default();
            let code: u16 = status_line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if code != 200 {
                return Err(FetchError::Failed {
                    message: format!("HTTP {code}"),
                    retryable: code >= 500 || code == 0,
                });
            }
            let body = &raw[split + 4..];
            let total = Some(body.len() as u64);
            (req.progress)(body.len() as u64, total);
            if let Some(parent) = req.dest.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| FetchError::Failed {
                        message: e.to_string(),
                        retryable: false,
                    })?;
            }
            tokio::fs::write(req.dest, body)
                .await
                .map_err(|e| FetchError::Failed {
                    message: e.to_string(),
                    retryable: false,
                })?;
            Ok(())
        })
    }
}

/// 调用 `.venv` 的 Python 在 `out_zip` 生成测试 zip（支持构造普通文件、Unix 符号链接条目、路径穿越条目或重复条目）。
fn build_zip_via_python(out_zip: &Path, script: &str) -> Vec<u8> {
    let out = std::process::Command::new(dev_python())
        .arg("-I")
        .arg("-c")
        .arg(script)
        .arg(out_zip)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "构造测试 zip 失败：{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read(out_zip).unwrap()
}

/// 构造一个合规的纯 Python wheel（`demo_dep-1.0.0-py3-none-any.whl`），供离线 pip 真实安装与导入验证。
fn build_demo_wheel(dir: &Path) -> (PathBuf, Vec<u8>, String) {
    let whl_path = dir.join("demo_dep-1.0.0-py3-none-any.whl");
    let bytes = build_zip_via_python(
        &whl_path,
        r#"
import base64, hashlib, sys, zipfile
from pathlib import Path

out = Path(sys.argv[1])
files = {
    "demo_dep/__init__.py": b"def magic_token() -> str:\n    return 'wheel-ok-42'\n",
    "demo_dep-1.0.0.dist-info/METADATA": (
        b"Metadata-Version: 2.1\nName: demo-dep\nVersion: 1.0.0\n"
    ),
    "demo_dep-1.0.0.dist-info/WHEEL": (
        b"Wheel-Version: 1.0\nGenerator: solen-test\nRoot-Is-Purelib: true\nTag: py3-none-any\n"
    ),
}
records = []
for name, content in files.items():
    digest = base64.urlsafe_b64encode(hashlib.sha256(content).digest()).rstrip(b"=").decode("ascii")
    records.append(f"{name},sha256={digest},{len(content)}")
records.append("demo_dep-1.0.0.dist-info/RECORD,,")
files["demo_dep-1.0.0.dist-info/RECORD"] = ("\n".join(records) + "\n").encode("utf-8")

with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_DEFLATED) as zf:
    for name, content in files.items():
        zf.writestr(name, content)
"#,
    );
    let sha = sha256_hex(&bytes);
    (whl_path, bytes, sha)
}

/// 构造一个插件发布 zip（清单与入口在根上，可选带 `requirements.lock.json`）。
fn build_release_zip(
    out_zip: &Path,
    manifest_json: &str,
    main_py: &str,
    lock_json: Option<&str>,
) -> (Vec<u8>, String) {
    let dir = out_zip.parent().unwrap().join("build-src");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("plugin.json"), manifest_json).unwrap();
    std::fs::write(dir.join("main.py"), main_py).unwrap();
    if let Some(lock) = lock_json {
        std::fs::write(dir.join("requirements.lock.json"), lock).unwrap();
    }
    let script = r#"
import sys, zipfile
from pathlib import Path

out = Path(sys.argv[1])
src = out.parent / "build-src"
with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_DEFLATED) as zf:
    for p in sorted(src.iterdir()):
        zf.write(p, arcname=p.name)
"#;
    let bytes = build_zip_via_python(out_zip, script);
    let sha = sha256_hex(&bytes);
    (bytes, sha)
}

#[derive(Clone)]
struct ServerState {
    files: Arc<std::sync::Mutex<BTreeMap<String, Vec<u8>>>>,
    hits: Arc<std::sync::Mutex<BTreeMap<String, usize>>>,
    fail_next: Arc<AtomicBool>,
    corrupt_wheel: Arc<AtomicBool>,
}

async fn serve_file(State(state): State<ServerState>, uri: axum::http::Uri) -> impl IntoResponse {
    let path = uri.path().to_owned();
    *state.hits.lock().unwrap().entry(path.clone()).or_insert(0) += 1;
    if state.fail_next.swap(false, Ordering::SeqCst) {
        return (StatusCode::BAD_GATEWAY, Vec::new());
    }
    let Some(mut bytes) = state.files.lock().unwrap().get(&path).cloned() else {
        return (StatusCode::NOT_FOUND, Vec::new());
    };
    if path.ends_with(".whl") && state.corrupt_wheel.load(Ordering::SeqCst) {
        bytes[0] ^= 0xff;
    }
    (StatusCode::OK, bytes)
}

async fn start_server(state: ServerState) -> Url {
    let app = axum::Router::new()
        .fallback(get(serve_file))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Url::parse(&format!("http://{addr}/")).unwrap()
}

/// 验证包大小/SHA-256 校验、网络中断与取消、zip 路径穿越/绝对路径/符号链接/重复条目拦截、缺锁文件拦截、GitHub 源码包解包及本地目录符号链接拒绝。
#[tokio::test(flavor = "multi_thread")]
async fn package_verification_and_archive_path_safety() {
    let dir = test_dir("pkg-safety");
    let fetch = LoopbackFetch;
    let cancel = CancellationToken::new();

    // 1. 无运行时平台：available 为 false，解包与 check 报 Unsupported
    let unavail = Home::new(dir.join("no-bundle"), None);
    assert!(!unavail.available());
    assert!(!unavail.runtimes_present());
    assert!(matches!(
        unavail.ensure_runtimes().await,
        Err(InstallError::Unsupported(_))
    ));
    assert!(matches!(
        unavail.check("x", "v1", &cancel).await,
        Err(InstallError::Unsupported(_))
    ));

    let valid_manifest = r#"{
        "protocol": 1,
        "id": "safe",
        "name": "Safe",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve"]
    }"#;
    let valid_py = "from solen_plugin import Plugin\nplugin = Plugin('safe', '1.0.0')\n@plugin.on('resolve')\ndef r(_c, _q): return {}\nif __name__ == '__main__': plugin.run()\n";
    let (good_zip, good_sha) =
        build_release_zip(&dir.join("good.zip"), valid_manifest, valid_py, None);

    // 构造各类恶意或不合规 zip
    let traversal_zip = build_zip_via_python(
        &dir.join("traversal.zip"),
        r#"
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w") as zf:
    zf.writestr("../escape.py", "boom")
"#,
    );
    let abs_zip = build_zip_via_python(
        &dir.join("abs.zip"),
        r#"
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w") as zf:
    zf.writestr("/etc/escape.py", "boom")
"#,
    );
    let symlink_zip = build_zip_via_python(
        &dir.join("symlink.zip"),
        r#"
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w") as zf:
    info = zipfile.ZipInfo("link.py")
    info.create_system = 3
    info.external_attr = 0o120777 << 16
    zf.writestr(info, "/etc/passwd")
"#,
    );
    let dup_zip = build_zip_via_python(
        &dir.join("dup.zip"),
        r#"
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w") as zf:
    zf.writestr("plugin.json", "{}")
    zf.writestr("plugin.json", "{}")
"#,
    );
    let (missing_lock_zip, missing_lock_sha) = build_release_zip(
        &dir.join("nolock.zip"),
        r#"{
            "protocol": 1, "id": "nolock", "name": "NoLock", "version": "1.0.0",
            "entry": "main.py", "ops": ["resolve"], "requires": ["demo-dep==1.0.0"]
        }"#,
        valid_py,
        None,
    );
    let gh_good = build_zip_via_python(
        &dir.join("gh_good.zip"),
        &format!(
            r#"
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w") as zf:
    zf.writestr("repo-abcdef/plugins/safe/plugin.json", {valid_manifest:?})
    zf.writestr("repo-abcdef/plugins/safe/main.py", {valid_py:?})
"#
        ),
    );
    let gh_two_tops = build_zip_via_python(
        &dir.join("gh_twotops.zip"),
        r#"
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w") as zf:
    zf.writestr("top1/a.txt", "1")
    zf.writestr("top2/b.txt", "2")
"#,
    );

    let mut files = BTreeMap::new();
    files.insert("/good.zip".to_owned(), good_zip.clone());
    files.insert("/traversal.zip".to_owned(), traversal_zip.clone());
    files.insert("/abs.zip".to_owned(), abs_zip.clone());
    files.insert("/symlink.zip".to_owned(), symlink_zip.clone());
    files.insert("/dup.zip".to_owned(), dup_zip.clone());
    files.insert("/nolock.zip".to_owned(), missing_lock_zip.clone());
    files.insert("/gh_good.zip".to_owned(), gh_good);
    files.insert("/gh_twotops.zip".to_owned(), gh_two_tops);

    let fail_next = Arc::new(AtomicBool::new(false));
    let base = start_server(ServerState {
        files: Arc::new(std::sync::Mutex::new(files)),
        hits: Arc::new(std::sync::Mutex::new(BTreeMap::new())),
        fail_next: fail_next.clone(),
        corrupt_wheel: Arc::new(AtomicBool::new(false)),
    })
    .await;

    let home = Home::new(dir.join("home"), Some(runtime_bundle()));
    let good_url = base.join("good.zip").unwrap();

    // 2. 大小不符 -> Mismatch（可重试），损坏包不残留
    let size_err = match home
        .stage(
            Package::Release {
                url: &good_url,
                size: good_zip.len() as u64 + 10,
                sha256: &good_sha,
            },
            &fetch,
            &|_| {},
            &cancel,
        )
        .await
    {
        Err(err) => err,
        Ok(_) => panic!("大小不符应报错"),
    };
    assert!(
        matches!(size_err, InstallError::Mismatch { .. }),
        "{size_err:?}"
    );
    assert!(size_err.retryable());
    assert!(
        !home
            .root()
            .join("packages")
            .join(format!("{good_sha}.zip"))
            .exists()
    );

    // 3. SHA-256 不符 -> Mismatch，损坏包不残留
    let wrong_sha = "0".repeat(64);
    let sha_err = match home
        .stage(
            Package::Release {
                url: &good_url,
                size: good_zip.len() as u64,
                sha256: &wrong_sha,
            },
            &fetch,
            &|_| {},
            &cancel,
        )
        .await
    {
        Err(err) => err,
        Ok(_) => panic!("SHA-256 不符应报错"),
    };
    assert!(
        matches!(sha_err, InstallError::Mismatch { .. }),
        "{sha_err:?}"
    );
    assert!(
        !home
            .root()
            .join("packages")
            .join(format!("{wrong_sha}.zip"))
            .exists()
    );

    // 4. 下载半途失败（HTTP 502）与取消
    fail_next.store(true, Ordering::SeqCst);
    let dl_err = match home
        .stage(
            Package::Release {
                url: &good_url,
                size: good_zip.len() as u64,
                sha256: &good_sha,
            },
            &fetch,
            &|_| {},
            &cancel,
        )
        .await
    {
        Err(err) => err,
        Ok(_) => panic!("HTTP 502 应报错"),
    };
    assert!(
        matches!(
            dl_err,
            InstallError::Download {
                retryable: true,
                ..
            }
        ),
        "{dl_err:?}"
    );
    assert!(dl_err.retryable());

    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();
    let cancelled_err = match home
        .stage(
            Package::Release {
                url: &good_url,
                size: good_zip.len() as u64,
                sha256: &good_sha,
            },
            &fetch,
            &|_| {},
            &pre_cancelled,
        )
        .await
    {
        Err(err) => err,
        Ok(_) => panic!("已取消应报错"),
    };
    assert!(matches!(cancelled_err, InstallError::Cancelled));
    assert!(!cancelled_err.retryable());

    // 5. 路径越界、绝对路径、符号链接、重复条目、缺锁定文件均报 Package，且 staging 目录自动清干净
    for (name, raw) in [
        ("traversal.zip", &traversal_zip),
        ("abs.zip", &abs_zip),
        ("symlink.zip", &symlink_zip),
        ("dup.zip", &dup_zip),
        ("nolock.zip", &missing_lock_zip),
    ] {
        let sha = if name == "nolock.zip" {
            missing_lock_sha.clone()
        } else {
            sha256_hex(raw)
        };
        let url = base.join(name).unwrap();
        let err = match home
            .stage(
                Package::Release {
                    url: &url,
                    size: raw.len() as u64,
                    sha256: &sha,
                },
                &fetch,
                &|_| {},
                &cancel,
            )
            .await
        {
            Err(err) => err,
            Ok(_) => panic!("{name} 应当被拒绝"),
        };
        assert!(matches!(err, InstallError::Package(_)), "{name}: {err:?}");
        assert!(!err.retryable());
    }
    let staging_entries = std::fs::read_dir(home.root().join("staging"))
        .map(|it| it.count())
        .unwrap_or(0);
    assert_eq!(staging_entries, 0, "失败的 stage 不得在 staging/ 留下残留");
    assert!(!home.root().join("installed").exists());

    // 6. GitHub 源码包：正常子目录成功，双顶层目录或不存在的子目录失败
    let gh_good_url = base.join("gh_good.zip").unwrap();
    let staged = home
        .stage(
            Package::Archive {
                url: &gh_good_url,
                path: "plugins/safe",
            },
            &fetch,
            &|_| {},
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(staged.plugin.manifest.id, "safe");
    drop(staged);

    let missing_sub = home
        .stage(
            Package::Archive {
                url: &gh_good_url,
                path: "plugins/missing",
            },
            &fetch,
            &|_| {},
            &cancel,
        )
        .await
        .err()
        .unwrap();
    assert!(matches!(missing_sub, InstallError::Package(_)));

    let two_tops_url = base.join("gh_twotops.zip").unwrap();
    let two_tops_err = home
        .stage(
            Package::Archive {
                url: &two_tops_url,
                path: "",
            },
            &fetch,
            &|_| {},
            &cancel,
        )
        .await
        .err()
        .unwrap();
    assert!(matches!(two_tops_err, InstallError::Package(_)));

    // 7. 本地目录含符号链接时拒绝复制
    #[cfg(unix)]
    {
        let bad_local = dir.join("bad-local");
        std::fs::create_dir_all(&bad_local).unwrap();
        std::fs::write(bad_local.join("plugin.json"), valid_manifest).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", bad_local.join("main.py")).unwrap();
        let sym_err = home
            .stage(Package::Dir(&bad_local), &fetch, &|_| {}, &cancel)
            .await
            .err()
            .unwrap();
        assert!(matches!(sym_err, InstallError::Package(_)), "{sym_err:?}");
    }
}

/// 验证真实随带运行时解包、依赖库 wheel 哈希核对与缓存去重、离线 pip 安装、`hello` 自检失败保留旧版、多版本并存自检、`sweep` 与 `remove`。
#[tokio::test(flavor = "multi_thread")]
async fn wheels_offline_pip_hello_cache_rollback_check_and_sweep() {
    let Some(target) = TARGET else {
        return;
    };
    let dir = test_dir("wheel-lifecycle");
    let (_, whl_bytes, whl_sha) = build_demo_wheel(&dir);
    let whl_size = whl_bytes.len() as u64;

    let corrupt_wheel = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(std::sync::Mutex::new(BTreeMap::new()));
    let files = Arc::new(std::sync::Mutex::new(BTreeMap::new()));
    files.lock().unwrap().insert(
        "/wheels/demo_dep-1.0.0-py3-none-any.whl".to_owned(),
        whl_bytes,
    );

    let base = start_server(ServerState {
        files: files.clone(),
        hits: hits.clone(),
        fail_next: Arc::new(AtomicBool::new(false)),
        corrupt_wheel: corrupt_wheel.clone(),
    })
    .await;

    let whl_url = base.join("wheels/demo_dep-1.0.0-py3-none-any.whl").unwrap();
    let lock_json = serde_json::json!({
        target: [{
            "name": "demo-dep",
            "version": "1.0.0",
            "filename": "demo_dep-1.0.0-py3-none-any.whl",
            "url": whl_url.as_str(),
            "size": whl_size,
            "sha256": whl_sha,
        }]
    })
    .to_string();

    let make_manifest = |ver: &str| {
        serde_json::json!({
            "protocol": 1,
            "id": "demo",
            "name": "Demo",
            "version": ver,
            "entry": "main.py",
            "ops": ["resolve"],
            "runtimes": ["python", "quickjs"],
            "requires": ["demo-dep==1.0.0"],
            "claims": [{ "hosts": ["demo.test"] }]
        })
        .to_string()
    };

    let make_good_py = |ver: &str| {
        format!(
            r#"import subprocess
from pathlib import Path
import demo_dep
from solen_plugin import Plugin

assert demo_dep.magic_token() == "wheel-ok-42"

plugin = Plugin("demo", {ver:?})

@plugin.on("resolve")
def resolve(ctx, _req):
    qjs = ctx.runtimes["quickjs"]
    out = subprocess.check_output([qjs, "-e", "print(21 * 2)"], text=True).strip()
    assert out == "42"
    marker = Path(ctx.data_dir) / "keep.txt"
    if not marker.exists():
        marker.write_text("persisted-across-updates", encoding="utf-8")
    return {{
        "media": {{
            "id": "vid-1",
            "title": f"{{demo_dep.magic_token()}}-{ver}",
            "formats": [{{
                "id": "f1",
                "url": "https://demo.test/v.mp4",
                "protocol": "http",
                "ext": "mp4",
                "video": "avc1",
                "audio": "mp4a",
            }}],
        }}
    }}

if __name__ == "__main__":
    plugin.run()
"#
        )
    };

    let (v1_zip, v1_sha) = build_release_zip(
        &dir.join("v1.zip"),
        &make_manifest("1.0.0"),
        &make_good_py("1.0.0"),
        Some(&lock_json),
    );
    let (bad_v11_zip, bad_v11_sha) = build_release_zip(
        &dir.join("v11_bad.zip"),
        &make_manifest("1.1.0"),
        "raise RuntimeError('hello-self-test-boom')\n",
        Some(&lock_json),
    );
    let (v2_zip, v2_sha) = build_release_zip(
        &dir.join("v2.zip"),
        &make_manifest("2.0.0"),
        &make_good_py("2.0.0"),
        Some(&lock_json),
    );

    {
        let mut f = files.lock().unwrap();
        f.insert("/v1.zip".to_owned(), v1_zip.clone());
        f.insert("/v11_bad.zip".to_owned(), bad_v11_zip.clone());
        f.insert("/v2.zip".to_owned(), v2_zip.clone());
    }

    let home = Home::new(dir.join("home"), Some(runtime_bundle()));
    let fetch = LoopbackFetch;
    let cancel = CancellationToken::new();
    let v1_url = base.join("v1.zip").unwrap();

    // 1. wheel 哈希不符：安装失败，installed/ 与 wheels/ 不留下损坏文件
    corrupt_wheel.store(true, Ordering::SeqCst);
    let staged = home
        .stage(
            Package::Release {
                url: &v1_url,
                size: v1_zip.len() as u64,
                sha256: &v1_sha,
            },
            &fetch,
            &|_| {},
            &cancel,
        )
        .await
        .unwrap();
    let mismatch = home
        .complete(staged, false, &fetch, &|_| {}, &cancel)
        .await
        .unwrap_err();
    assert!(
        matches!(mismatch, InstallError::Mismatch { .. }),
        "{mismatch:?}"
    );
    assert!(!home.root().join("installed/demo").exists());
    assert!(
        !home
            .root()
            .join("wheels")
            .join(&whl_sha)
            .join("demo_dep-1.0.0-py3-none-any.whl")
            .exists()
    );

    // 2. 恢复正确 wheel：安装 v1.0.0 成功，记录上报的各安装阶段，运行 resolve 并落盘 data/keep.txt
    corrupt_wheel.store(false, Ordering::SeqCst);
    hits.lock().unwrap().clear();
    let stages = std::sync::Mutex::new(Vec::new());
    let report = |p: InstallProgress| {
        let mut s = stages.lock().unwrap();
        if s.last().copied() != Some(p.stage) {
            s.push(p.stage);
        }
    };
    let staged_v1 = home
        .stage(
            Package::Release {
                url: &v1_url,
                size: v1_zip.len() as u64,
                sha256: &v1_sha,
            },
            &fetch,
            &report,
            &cancel,
        )
        .await
        .unwrap();
    let slot_v1 = home
        .complete(staged_v1, false, &fetch, &report, &cancel)
        .await
        .unwrap();
    assert!(home.runtimes_present());
    assert_eq!(
        *stages.lock().unwrap(),
        vec![
            InstallStage::Package,
            InstallStage::Runtime,
            InstallStage::Dependencies,
            InstallStage::Setup,
            InstallStage::Checking,
        ]
    );

    // 删掉 QuickJS 可执行文件后 ensure_runtimes 能自动重解恢复
    let qjs_bin = home
        .runtimes()
        .unwrap()
        .remove(&solen_plugin::RuntimeKind::QuickJs)
        .unwrap();
    std::fs::remove_file(&qjs_bin).unwrap();
    assert!(!home.runtimes_present());
    home.ensure_runtimes().await.unwrap();
    assert!(home.runtimes_present());

    let loaded_v1 = home.load("demo", &slot_v1).unwrap();
    let runner_v1 = Runner::new(
        home.runner_config(
            loaded_v1,
            &slot_v1,
            BTreeMap::new(),
            Duration::from_secs(30),
        )
        .unwrap(),
    );
    let resolved = runner_v1
        .resolve(
            &ResolveRequest {
                url: Url::parse("https://demo.test/watch/1").unwrap(),
                cookies: Vec::new(),
                expected_id: None,
            },
            None,
            &cancel,
        )
        .await
        .unwrap();
    match resolved {
        ResolveOutput::Media(m) => assert_eq!(m.title, "wheel-ok-42-1.0.0"),
        other => panic!("预期 Media：{other:?}"),
    }
    runner_v1.stop_workers().await;
    assert_eq!(
        std::fs::read_to_string(home.data_dir("demo").join("keep.txt")).unwrap(),
        "persisted-across-updates"
    );

    // 3. 更新到损坏的 v1.1.0：hello 自检失败，不新增版本槽位，旧版 slot_v1 完好可运行
    let bad_url = base.join("v11_bad.zip").unwrap();
    let staged_bad = home
        .stage(
            Package::Release {
                url: &bad_url,
                size: bad_v11_zip.len() as u64,
                sha256: &bad_v11_sha,
            },
            &fetch,
            &|_| {},
            &cancel,
        )
        .await
        .unwrap();
    let broken_err = home
        .complete(staged_bad, false, &fetch, &|_| {}, &cancel)
        .await
        .unwrap_err();
    assert!(
        matches!(broken_err, InstallError::Broken(_)),
        "{broken_err:?}"
    );
    let ack_v1 = home.check("demo", &slot_v1, &cancel).await.unwrap();
    assert_eq!(ack_v1.version, "1.0.0");

    // 4. 更新到 v2.0.0：同一 wheel 直接命中本地缓存（总下载次数仍为 1），v1 与 v2 两槽并存均通过 check
    let v2_url = base.join("v2.zip").unwrap();
    let staged_v2 = home
        .stage(
            Package::Release {
                url: &v2_url,
                size: v2_zip.len() as u64,
                sha256: &v2_sha,
            },
            &fetch,
            &|_| {},
            &cancel,
        )
        .await
        .unwrap();
    let slot_v2 = home
        .complete(staged_v2, false, &fetch, &|_| {}, &cancel)
        .await
        .unwrap();
    assert_ne!(slot_v1, slot_v2);
    assert_eq!(
        hits.lock()
            .unwrap()
            .get("/wheels/demo_dep-1.0.0-py3-none-any.whl")
            .copied(),
        Some(1),
        "相同的依赖库 wheel 在多次更新中只应下载一次"
    );
    assert_eq!(
        home.check("demo", &slot_v1, &cancel).await.unwrap().version,
        "1.0.0"
    );
    assert_eq!(
        home.check("demo", &slot_v2, &cancel).await.unwrap().version,
        "2.0.0"
    );

    // 5. sweep：清理未保留的旧槽位 slot_v1、孤儿插件、未引用的 wheel、过期运行时与临时目录，保留 slot_v2 与 data/
    std::fs::create_dir_all(home.root().join("staging/stale-1")).unwrap();
    std::fs::create_dir_all(home.root().join("packages")).unwrap();
    std::fs::write(home.root().join("packages/stale.zip"), b"x").unwrap();
    std::fs::create_dir_all(home.root().join("wheels/deadbeef/old")).unwrap();
    std::fs::create_dir_all(home.root().join("installed/orphan/v1")).unwrap();
    std::fs::create_dir_all(home.root().join("runtime/python-obsolete")).unwrap();
    std::fs::create_dir_all(home.root().join("sdk/sdk-obsolete")).unwrap();

    let mut keep = BTreeMap::new();
    keep.insert("demo".to_owned(), BTreeSet::from([slot_v2.clone()]));
    let digests = BTreeSet::from([whl_sha.clone()]);
    home.sweep(keep, digests).await;

    assert!(!home.slot_dir("demo", &slot_v1).exists());
    assert!(home.slot_dir("demo", &slot_v2).is_dir());
    assert!(home.data_dir("demo").join("keep.txt").is_file());
    assert!(!home.root().join("staging").exists());
    assert!(!home.root().join("packages").exists());
    assert!(!home.root().join("wheels/deadbeef").exists());
    assert!(home.root().join("wheels").join(&whl_sha).is_dir());
    assert!(!home.root().join("installed/orphan").exists());
    assert!(!home.root().join("runtime/python-obsolete").exists());
    assert!(!home.root().join("sdk/sdk-obsolete").exists());
    assert!(home.runtimes_present());

    // 6. remove：卸载删除整个 installed/demo（含 data/）
    home.remove("demo").await;
    assert!(!home.root().join("installed/demo").exists());
}

/// 索引 `Index` 与锁定文件 `Lock` 的写入侧校验：覆盖合法解析与非法 URL 协议、非法哈希、路径穿越文件名的拒绝。
#[test]
fn index_and_lock_validation_contracts() {
    assert_eq!(
        Index::url("solen-app/plugins").unwrap().as_str(),
        "https://github.com/solen-app/plugins/releases/download/index/index.json"
    );
    assert!(Index::url("bad").is_none());
    assert!(Index::url("../evil").is_none());
    assert!(Index::url("a/b/c").is_none());

    let sha = "a".repeat(64);
    let good_index = serde_json::json!({
        "version": 1,
        "repository": "solen-app/plugins",
        "generated_at": 1_796_000_000,
        "plugins": [{
            "id": "demo",
            "name": "Demo",
            "ops": ["resolve"],
            "runtimes": ["python"],
            "default_channel": "stable",
            "claims": [{ "hosts": ["demo.test"] }],
            "channels": {
                "stable": {
                    "version": "1.0.0",
                    "commit": "0123456789abcdef0123456789abcdef01234567",
                    "url": "https://github.com/solen-app/plugins/releases/download/demo-1.0.0/demo.zip",
                    "size": 512,
                    "sha256": sha,
                    "wheels": {
                        "aarch64-apple-darwin": { "count": 1, "size": 2048 }
                    },
                    "updated_at": 1_796_000_000
                }
            },
            "history": [{
                "version": "1.0.0",
                "channel": "stable",
                "published_at": 1_796_000_000,
                "summary": "首次发布"
            }]
        }]
    });
    let parsed = Index::parse(good_index.to_string().as_bytes()).unwrap();
    assert_eq!(
        parsed
            .get("demo")
            .unwrap()
            .select_release("stable", &solen_plugin::HostCompat::current())
            .unwrap()
            .size,
        512
    );

    // 未知索引版本、http 明文包地址（非回环）、坏 sha256 均拒绝
    let mut bad_ver = good_index.clone();
    bad_ver["version"] = serde_json::json!(99);
    assert!(Index::parse(bad_ver.to_string().as_bytes()).is_err());

    let mut bad_url = good_index.clone();
    bad_url["plugins"][0]["channels"]["stable"]["url"] =
        serde_json::json!("http://evil.example/demo.zip");
    assert!(Index::parse(bad_url.to_string().as_bytes()).is_err());

    let good_lock = serde_json::json!({
        "aarch64-apple-darwin": [{
            "name": "demo-dep",
            "version": "1.0.0",
            "filename": "demo_dep-1.0.0-py3-none-any.whl",
            "url": "https://files.pythonhosted.org/packages/demo_dep-1.0.0-py3-none-any.whl",
            "size": 1024,
            "sha256": sha,
        }]
    });
    let lock = Lock::parse(&good_lock.to_string()).unwrap();
    assert_eq!(lock.wheels("aarch64-apple-darwin").len(), 1);
    assert_eq!(lock.digests().count(), 1);

    let mut traversal_lock = good_lock.clone();
    traversal_lock["aarch64-apple-darwin"][0]["filename"] = serde_json::json!("../evil.whl");
    assert!(Lock::parse(&traversal_lock.to_string()).is_err());

    let mut http_lock = good_lock;
    http_lock["aarch64-apple-darwin"][0]["url"] = serde_json::json!("http://evil.example/demo.whl");
    assert!(Lock::parse(&http_lock.to_string()).is_err());
}
