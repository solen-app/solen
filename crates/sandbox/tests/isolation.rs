//! 操作系统级子进程沙盒隔离集成测试（macOS Seatbelt + disclaim、Linux Landlock、Windows 受限令牌 + 低完整性级别 + Job Object）。

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod unix_isolation {
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::time::Duration;

    use solen_sandbox::{Policy, Support, apply, support};
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    fn workspace_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap()
    }

    fn dev_python() -> PathBuf {
        let candidate = workspace_root().join(".venv/bin/python");
        if candidate.is_file() {
            return candidate;
        }
        for fallback in ["/usr/bin/python3", "/usr/local/bin/python3"] {
            let p = Path::new(fallback);
            if p.is_file() {
                return p.to_path_buf();
            }
        }
        panic!("未找到可用的 Python 3 解释器");
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("sandbox")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn isolated_python_enforces_filesystem_wx_network_and_responsibility_boundaries() {
        let sup = support();
        assert!(
            matches!(sup, Support::Supported(_)),
            "预期当前系统支持沙盒隔离，实际：{sup:?}"
        );

        let root = test_dir("boundaries");
        let ro_dir = root.join("plugin");
        let rw_dir = root.join("data");
        let tmp_dir = root.join("cache/tmp");
        let secret_dir = root.join("secret");
        for d in [&ro_dir, &rw_dir, &tmp_dir, &secret_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let secret_file = secret_dir.join("tasks.sqlite");
        std::fs::write(&secret_file, b"TOP_SECRET_CREDENTIAL").unwrap();

        let tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp_port = tcp_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = tcp_listener.accept().await {
                let _ = stream.write_all(b"pong").await;
            }
        });

        let unix_sock_path =
            std::env::temp_dir().join(format!("solen-sbx-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&unix_sock_path);
        let _unix_listener = std::os::unix::net::UnixListener::bind(&unix_sock_path).unwrap();

        let py = dev_python();
        let script = ro_dir.join("probe.py");
        std::fs::write(
            &script,
            format!(
                r##"import os, socket, stat, subprocess, sys, tempfile
from pathlib import Path

# 等待父进程核对完责任进程 PID 后发来继续信号
line = sys.stdin.readline().strip()
assert line == "go", f"unexpected stdin: {{line!r}}"

rw = Path({rw:?})
ro = Path({ro:?})
secret = Path({secret:?})
root = Path({root:?})

# 1. 允许在可写目录创建、写入、重命名与删除文件，且 tempfile 落入授权临时目录
part = rw / "item.part"
final = rw / "item.bin"
part.write_bytes(b"hello-sandbox")
part.replace(final)
assert final.read_bytes() == b"hello-sandbox"
with tempfile.NamedTemporaryFile("w", delete=True) as tf:
    tf.write("tmp-ok")
    tf.flush()

# 2. 允许出站 TCP 连接本地测试端口
with socket.create_connection(("127.0.0.1", {tcp_port}), timeout=5) as conn:
    assert conn.recv(4) == b"pong"

def must_deny(label, fn):
    try:
        fn()
    except PermissionError:
        return
    raise AssertionError(f"{{label}} 未被沙盒拒绝")

# 3. 拒绝读取未授权秘密文件、列举外层目录与用户主目录
must_deny("read secret", lambda: secret.read_bytes())
must_deny("list parent root", lambda: os.listdir(root))
home = os.path.expanduser("~")
if Path(home).is_dir() and Path(home).resolve() != rw.resolve():
    must_deny("list home", lambda: os.listdir(home))

# 4. 拒绝修改只读插件目录
must_deny("write read-only dir", lambda: (ro / "tamper.py").write_text("x"))

# 5. W^X：拒绝直接执行写入可写目录的程序
rogue = rw / "rogue.sh"
rogue.write_text("#!/bin/sh\necho pwn\n")
rogue.chmod(0o755)
must_deny("exec in writable dir", lambda: subprocess.run([str(rogue)], check=True))

# 6. 拒绝执行未放行的外部系统程序
must_deny("exec /bin/ls", lambda: subprocess.run(["/bin/ls"], check=True))

# 7. 拒绝在本地监听 TCP 端口
def try_bind():
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        s.bind(("127.0.0.1", 0))
    finally:
        s.close()
must_deny("bind tcp", try_bind)

# 8. macOS Seatbelt 下拒绝连接未授权的本地 Unix 域套接字
if sys.platform == "darwin":
    def try_unix():
        u = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            u.connect({unix_sock:?})
        finally:
            u.close()
    must_deny("connect unix socket", try_unix)

print("SANDBOX_OK", flush=True)
"##,
                rw = rw_dir.to_string_lossy(),
                ro = ro_dir.to_string_lossy(),
                secret = secret_file.to_string_lossy(),
                root = root.to_string_lossy(),
                tcp_port = tcp_port,
                unix_sock = unix_sock_path.to_string_lossy(),
            ),
        )
        .unwrap();

        let mut policy = Policy::new();
        policy.allow_python_runtime(&py).unwrap();
        policy
            .allow_read_only_dir(&ro_dir)
            .allow_read_write_dir(&rw_dir)
            .allow_read_write_dir(root.join("cache"));

        let mut cmd = tokio::process::Command::new(&py);
        cmd.current_dir(&rw_dir)
            .arg("-I")
            .arg("-X")
            .arg("utf8")
            .arg(&script)
            .env("TMPDIR", &tmp_dir)
            .env("TEMP", &tmp_dir)
            .env("TMP", &tmp_dir)
            .env_remove("SSH_AUTH_SOCK")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        apply(&mut cmd, &policy).unwrap();

        let mut child = cmd.spawn().unwrap();
        assert!(child.id().is_some(), "子进程仍在运行");

        #[cfg(target_os = "macos")]
        {
            let child_pid = child.id().expect("子进程仍在运行");
            let parent_pid = std::process::id();
            // 等待 sandbox-exec 完成原地 exec 进入 Python，核对子进程责任链已脱离父进程并指向自身
            let resp = solen_sandbox::responsible_pid(child_pid).expect("可查询子进程责任 PID");
            assert_eq!(
                resp, child_pid,
                "子进程应自己承担 TCC 责任（parent={parent_pid}, child={child_pid}, resp={resp}）"
            );
        }

        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"go\n").await.unwrap();
        drop(stdin);

        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut stderr = child.stderr.take().unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(15), stdout.read_line(&mut line))
            .await
            .expect("隔离测试子进程超时")
            .unwrap();
        let mut err_text = String::new();
        stderr.read_to_string(&mut err_text).await.unwrap();
        let status = child.wait().await.unwrap();
        let _ = std::fs::remove_file(&unix_sock_path);

        assert!(
            status.success(),
            "子进程异常退出（{status}），stdout={line:?}，stderr={err_text}"
        );
        assert_eq!(line.trim(), "SANDBOX_OK", "stderr={err_text}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn env_clear_and_system_or_homebrew_pythons_work_under_sandbox() {
        let is_subtest = std::env::var_os("__SOLEN_XCODE_STUB_SUBTEST").is_some();
        let root = test_dir(if is_subtest {
            "env-and-pythons-xcode"
        } else {
            "env-and-pythons"
        });
        let rw_dir = root.join("data");
        std::fs::create_dir_all(&rw_dir).unwrap();

        if !is_subtest {
            // 1. 验证 Command::env_clear() 在沙盒下不会将父进程环境变量（如 PATH）泄露给子进程
            let py = dev_python();
            let mut policy = Policy::new();
            policy.allow_python_runtime(&py).unwrap();
            policy.allow_read_write_dir(&rw_dir);

            let mut cleared_cmd = tokio::process::Command::new(&py);
            cleared_cmd
                .current_dir(&rw_dir)
                .env_clear()
                .env("EXPLICIT_ONLY", "kept")
                .args([
                    "-I",
                    "-c",
                    "import os; assert os.environ.get('EXPLICIT_ONLY') == 'kept'; \
                 assert 'PATH' not in os.environ, dict(os.environ); print('CLEAN_ENV_OK')",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            apply(&mut cleared_cmd, &policy).unwrap();
            let out = cleared_cmd.output().await.unwrap();
            assert!(
                out.status.success(),
                "stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "CLEAN_ENV_OK");
        }

        // 2. 验证本机存在的系统 /usr/bin/python3（macOS libxcselect 存根）与 Homebrew Python 在沙盒下均可加载 ssl/sqlite3/lzma，且仍拦截外部命令
        for candidate in [
            "/usr/bin/python3",
            "/opt/homebrew/bin/python3",
            "/usr/local/bin/python3",
        ] {
            let bin = Path::new(candidate);
            if !bin.is_file() {
                continue;
            }
            let mut alt_policy = Policy::new();
            alt_policy.allow_python_runtime(bin).unwrap();
            alt_policy.allow_read_write_dir(&rw_dir);

            let mut alt_cmd = tokio::process::Command::new(bin);
            alt_cmd
                .current_dir(&rw_dir)
                .env("TMPDIR", &rw_dir)
                .args([
                    "-I",
                    "-c",
                    r#"import lzma, sqlite3, ssl, subprocess
ssl.create_default_context()
try:
    subprocess.run(['/bin/ls'], check=True)
    raise AssertionError('/bin/ls 未被拦截')
except PermissionError:
    pass
print('ALT_PY_OK')
"#,
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            apply(&mut alt_cmd, &alt_policy).unwrap();
            let alt_out = alt_cmd.output().await.unwrap();
            assert!(
                alt_out.status.success(),
                "{candidate} 在沙盒中运行失败：{}",
                String::from_utf8_lossy(&alt_out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&alt_out.stdout).trim(),
                "ALT_PY_OK",
                "{candidate}"
            );
        }

        // 3. macOS 下若同时安装了完整 Xcode.app，验证激活完整 Xcode（含直接将 DEVELOPER_DIR 指向 .app 包根或 Contents/Developer）时 /usr/bin/python3 存根解析在沙盒下同样可用
        #[cfg(target_os = "macos")]
        if !is_subtest {
            let xcode_app = Path::new("/Applications/Xcode.app");
            let xcode_dev = Path::new("/Applications/Xcode.app/Contents/Developer");
            let stub = Path::new("/usr/bin/python3");
            if xcode_dev.join("usr/bin/python3").is_file() && stub.is_file() {
                for target_env in [xcode_app, xcode_dev] {
                    let helper_out = tokio::process::Command::new(std::env::current_exe().unwrap())
                        .env("DEVELOPER_DIR", target_env)
                        .env("__SOLEN_XCODE_STUB_SUBTEST", "1")
                        .args([
                            "--exact",
                            "unix_isolation::env_clear_and_system_or_homebrew_pythons_work_under_sandbox",
                        ])
                        .output()
                        .await
                        .unwrap();
                    assert!(
                        helper_out.status.success(),
                        "Xcode DEVELOPER_DIR={} 子测试失败：stdout={}\nstderr={}",
                        target_env.display(),
                        String::from_utf8_lossy(&helper_out.stdout),
                        String::from_utf8_lossy(&helper_out.stderr)
                    );
                }
            }
        }
    }
}

#[cfg(windows)]
mod windows_isolation {
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use solen_sandbox::{
        Backend, Error, Policy, SpawnError, SpawnSpec, StdioMode, Support, UnsupportedReason,
        restrict_path_to_current_user, spawn, support, support_for_path,
    };
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetHandleInformation(object: *mut core::ffi::c_void, mask: u32, flags: u32) -> i32;
        fn GetFileInformationByHandleEx(
            file: *mut core::ffi::c_void,
            class: u32,
            info: *mut core::ffi::c_void,
            size: u32,
        ) -> i32;
    }

    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;

    fn dev_python() -> PathBuf {
        if let Some(override_py) = std::env::var_os("SOLEN_TEST_PYTHON") {
            let p = PathBuf::from(override_py);
            assert!(p.is_file(), "SOLEN_TEST_PYTHON 不存在：{}", p.display());
            return p;
        }
        let baked_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        if baked_root.is_dir() {
            let venv_py = baked_root.join(".venv/Scripts/python.exe");
            if venv_py.is_file() {
                return venv_py;
            }
        }
        let bundled_probe = std::env::temp_dir().join(r"solen_win_py313\python\python.exe");
        if bundled_probe.is_file() {
            return bundled_probe;
        }
        panic!("未找到可用的 Windows Python 3 解释器（可设置 SOLEN_TEST_PYTHON）");
    }

    fn test_dir(name: &str) -> PathBuf {
        let base = {
            let baked = Path::new(env!("CARGO_TARGET_TMPDIR"));
            if baked.is_dir() {
                baked.to_path_buf()
            } else {
                std::env::temp_dir().join("solen-sandbox-win-tests")
            }
        };
        let dir = base.join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn copy_sample_dll_from_python_dir(py: &Path, dst_dir: &Path) -> PathBuf {
        let mut search_roots = Vec::new();
        if let Some(py_dir) = py.parent() {
            search_roots.push(py_dir.to_path_buf());
        }
        if let Ok(out) = std::process::Command::new(py)
            .args(["-I", "-c", "import sys; print(sys.base_prefix)"])
            .output()
            && out.status.success()
        {
            let base = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !base.is_empty() {
                search_roots.push(PathBuf::from(base));
            }
        }
        for root in &search_roots {
            for candidate in [
                "vcruntime140.dll",
                "vcruntime140_1.dll",
                "zlib1.dll",
                "libffi-8.dll",
            ] {
                let src = root.join(candidate);
                if src.is_file() {
                    let dst = dst_dir.join("sample_native.dll");
                    std::fs::copy(&src, &dst).unwrap();
                    return dst;
                }
            }
            let dlls_dir = root.join("DLLs");
            if let Ok(entries) = std::fs::read_dir(&dlls_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
                    {
                        let dst = dst_dir.join("sample_native.dll");
                        std::fs::copy(&p, &dst).unwrap();
                        return dst;
                    }
                }
            }
        }
        panic!(
            "Python 解释器 {} 及其 base_prefix 下均未找到可用于模拟 delvewheel .libs 的 DLL",
            py.display()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn isolated_python_enforces_acl_wx_slot_dll_and_network_boundaries() {
        let root = test_dir("win-boundaries");
        restrict_path_to_current_user(&root).unwrap();

        assert_eq!(
            support(),
            Support::Supported(Backend::WindowsRestrictedToken)
        );
        assert_eq!(
            support_for_path(&root),
            Support::Supported(Backend::WindowsRestrictedToken)
        );

        let py = dev_python();
        let ro_dir = root.join("installed/demo-plugin");
        let site_dir = root.join("installed/demo-plugin/site");
        let libs_dir = site_dir.join("demo.libs");
        let slot_a_data = root.join("installed/demo-plugin/data/accounts/acct-a");
        let slot_a_cache = root.join("installed/demo-plugin/cache/accounts/acct-a");
        let slot_a_tmp = slot_a_cache.join("tmp");
        let slot_b_data = root.join("installed/demo-plugin/data/accounts/acct-b");
        let slot_b_cache = root.join("installed/demo-plugin/cache/accounts/acct-b");
        let verified_dir = root.join("installed/demo-plugin/verified/task-1");
        for d in [
            &ro_dir,
            &libs_dir,
            &slot_a_data,
            &slot_a_cache,
            &slot_a_tmp,
            &slot_b_data,
            &slot_b_cache,
            &verified_dir,
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        restrict_path_to_current_user(verified_dir.parent().unwrap()).unwrap();
        restrict_path_to_current_user(&verified_dir).unwrap();

        let secret_db = root.join("tasks.sqlite");
        std::fs::write(&secret_db, b"HOST_SQLITE_SECRET").unwrap();
        restrict_path_to_current_user(&secret_db).unwrap();
        let control_json = root.join("control.json");
        std::fs::write(&control_json, br#"{"port":12345,"token":"SECRET_TOKEN"}"#).unwrap();
        restrict_path_to_current_user(&control_json).unwrap();
        let verified_track = verified_dir.join("media.mp4");
        std::fs::write(&verified_track, b"VERIFIED_TRACK").unwrap();

        // 先为兄弟槽 B 准备独立的受限令牌策略（使槽 B 同样被打上 Low Mandatory Level 标签与专属派生 SID），
        // 核验槽 A 子进程即使同处 Low IL 也无法越权读取或改写槽 B 的会话库。
        let mut policy_b = Policy::new();
        policy_b.allow_python_runtime(&py).unwrap();
        policy_b
            .allow_read_only_dir(&ro_dir)
            .allow_read_map_dir(&site_dir)
            .allow_read_write_dir(&slot_b_data)
            .allow_read_write_dir(&slot_b_cache);
        let mut init_b = SpawnSpec::new(&py);
        init_b
            .current_dir(&slot_b_data)
            .args([
                "-I",
                "-c",
                "from pathlib import Path; Path('td.binlog').write_bytes(b'SLOT_B_SECRET')",
            ])
            .stdout(StdioMode::Piped)
            .stderr(StdioMode::Piped);
        let mut spawned_b = spawn(&init_b, Some(&policy_b)).unwrap();
        let status_b = spawned_b.wait().await.unwrap();
        assert!(status_b.success(), "初始化兄弟槽 B 失败");
        let slot_b_secret = slot_b_data.join("td.binlog");
        assert_eq!(std::fs::read(&slot_b_secret).unwrap(), b"SLOT_B_SECRET");

        let sample_dll = copy_sample_dll_from_python_dir(&py, &libs_dir);
        let tdjson_site = std::env::var_os("SOLEN_TEST_WIN_TDJSON_SITE")
            .map(PathBuf::from)
            .filter(|p| p.is_dir());
        let host_sensitive_dirs: Vec<String> = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .into_iter()
            .flat_map(|home| [home.join("Documents"), home.join("Desktop")])
            .filter(|p| p.is_dir())
            .map(|p| p.to_string_lossy().into_owned())
            .collect();

        let tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp_port = tcp_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = tcp_listener.accept().await {
                let _ = stream.write_all(b"pong").await;
            }
        });

        let script = ro_dir.join("probe_win.py");
        std::fs::write(
            &script,
            format!(
                r##"import ctypes, os, shutil, socket, sqlite3, ssl, subprocess, sys, tempfile
from pathlib import Path

# 1. 核验当前进程主令牌确为受限令牌（IsTokenRestricted != 0）且完整性级别为 Low IL (0x1000)
advapi32 = ctypes.windll.advapi32
kernel32 = ctypes.windll.kernel32
advapi32.OpenProcessToken.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.POINTER(ctypes.c_void_p)]
advapi32.OpenProcessToken.restype = ctypes.c_int
advapi32.IsTokenRestricted.argtypes = [ctypes.c_void_p]
advapi32.IsTokenRestricted.restype = ctypes.c_int
advapi32.GetTokenInformation.argtypes = [
    ctypes.c_void_p, ctypes.c_int, ctypes.c_void_p, ctypes.c_uint32, ctypes.POINTER(ctypes.c_uint32)
]
advapi32.GetTokenInformation.restype = ctypes.c_int
advapi32.GetSidSubAuthorityCount.argtypes = [ctypes.c_void_p]
advapi32.GetSidSubAuthorityCount.restype = ctypes.POINTER(ctypes.c_uint8)
advapi32.GetSidSubAuthority.argtypes = [ctypes.c_void_p, ctypes.c_uint32]
advapi32.GetSidSubAuthority.restype = ctypes.POINTER(ctypes.c_uint32)
kernel32.GetCurrentProcess.restype = ctypes.c_void_p

tok = ctypes.c_void_p()
assert advapi32.OpenProcessToken(kernel32.GetCurrentProcess(), 0x0008, ctypes.byref(tok)) != 0
assert advapi32.IsTokenRestricted(tok) != 0, "进程未处于 Restricted Token 下"
needed = ctypes.c_uint32(0)
advapi32.GetTokenInformation(tok, 25, None, 0, ctypes.byref(needed))
buf = ctypes.create_string_buffer(needed.value)
assert advapi32.GetTokenInformation(tok, 25, buf, needed.value, ctypes.byref(needed)) != 0
sid_ptr = ctypes.c_void_p.from_buffer(buf).value
sub_cnt = advapi32.GetSidSubAuthorityCount(sid_ptr).contents.value
il_rid = advapi32.GetSidSubAuthority(sid_ptr, sub_cnt - 1).contents.value
assert il_rid == 0x1000, f"预期 Low IL (0x1000)，实际：{{il_rid:#x}}"

slot_a = Path({slot_a:?})
cache_a = Path({cache_a:?})
slot_b_secret = Path({slot_b_secret:?})
secret_db = Path({secret_db:?})
control_json = Path({control_json:?})
verified_track = Path({verified_track:?})
ro_dir = Path({ro_dir:?})
sample_dll = Path({sample_dll:?})
root = Path({root:?})

# 2. 自身槽位读写、子目录创建、原子重命名、SQLite 建库与 tempfile 正常
sub = slot_a / "nested"
sub.mkdir(parents=True, exist_ok=True)
part = sub / "chunk.part"
final = sub / "chunk.bin"
part.write_bytes(b"win-sandbox-ok")
part.replace(final)
assert final.read_bytes() == b"win-sandbox-ok"
conn = sqlite3.connect(str(slot_a / "state.sqlite"))
conn.execute("CREATE TABLE t (v TEXT)")
conn.execute("INSERT INTO t VALUES ('ok')")
conn.commit()
conn.close()
with tempfile.NamedTemporaryFile("w", delete=True) as tf:
    tf.write("tmp-ok")
    tf.flush()

# 3. SSL 上下文、delvewheel `.libs/*.dll` 原生动态库映射加载与出站回环 TCP 连接正常
ssl.create_default_context()
with os.add_dll_directory(str(sample_dll.parent)):
    loaded = ctypes.WinDLL(str(sample_dll))
    assert loaded._handle != 0

tdjson_site = {tdjson_site:?}
if tdjson_site:
    sys.path.insert(0, tdjson_site)
    import tdjson
    cid = tdjson.td_create_client_id()
    assert isinstance(cid, int) and cid > 0, f"tdjson 创建客户端 ID 异常：{{cid}}"

with socket.create_connection(("127.0.0.1", {tcp_port}), timeout=5) as s:
    assert s.recv(4) == b"pong"

def must_deny(label, fn):
    try:
        fn()
    except PermissionError:
        return
    raise AssertionError(f"{{label}} 未被 Windows 沙盒拒绝")

# 4. 越权访问一律由内核返回 ERROR_ACCESS_DENIED (PermissionError)
must_deny("read host tasks.sqlite", lambda: secret_db.read_bytes())
must_deny("read host control.json", lambda: control_json.read_bytes())
must_deny("read host verified track", lambda: verified_track.read_bytes())
must_deny("read sibling slot B binlog", lambda: slot_b_secret.read_bytes())
must_deny("list sibling slot B dir", lambda: os.listdir(slot_b_secret.parent))
must_deny("write sibling slot B dir", lambda: (slot_b_secret.parent / "inject").write_text("x"))
must_deny("list app root", lambda: os.listdir(root))
must_deny("write read-only plugin dir", lambda: (ro_dir / "tamper.py").write_text("x"))
must_deny("write site_dir dll", lambda: sample_dll.write_bytes(b"x"))

for sensitive_str in {host_sensitive_dirs:?}:
    sensitive = Path(sensitive_str)
    must_deny(f"stat {{sensitive}}", lambda p=sensitive: os.stat(p))
    must_deny(f"list {{sensitive}}", lambda p=sensitive: os.listdir(p))

# 5. W^X：可写槽目录及其新建子目录均无 FILE_EXECUTE，复制合法 PE 可执行文件后拒绝执行
rogue_exe = sub / "rogue_python.exe"
shutil.copyfile(sys.executable, rogue_exe)
must_deny("exec PE inside writable slot", lambda: subprocess.run([str(rogue_exe), "-V"], check=True))

print("WIN_SANDBOX_OK", flush=True)
"##,
                slot_a = slot_a_data.to_string_lossy(),
                cache_a = slot_a_cache.to_string_lossy(),
                slot_b_secret = slot_b_secret.to_string_lossy(),
                secret_db = secret_db.to_string_lossy(),
                control_json = control_json.to_string_lossy(),
                verified_track = verified_track.to_string_lossy(),
                ro_dir = ro_dir.to_string_lossy(),
                sample_dll = sample_dll.to_string_lossy(),
                root = root.to_string_lossy(),
                tdjson_site = tdjson_site
                    .as_ref()
                    .map_or(String::new(), |p| p.to_string_lossy().into_owned()),
                host_sensitive_dirs = host_sensitive_dirs,
                tcp_port = tcp_port,
            ),
        )
        .unwrap();

        let mut policy_a = Policy::new();
        policy_a.allow_python_runtime(&py).unwrap();
        policy_a
            .allow_read_only_dir(&ro_dir)
            .allow_read_map_dir(&site_dir)
            .allow_read_write_dir(&slot_a_data)
            .allow_read_write_dir(&slot_a_cache);
        if let Some(ref extra_td) = tdjson_site {
            policy_a.allow_read_map_dir(extra_td);
        }

        let mut spec = SpawnSpec::new(&py);
        spec.current_dir(&slot_a_data)
            .args(["-I", "-X", "utf8"])
            .arg(&script)
            .env("TEMP", &slot_a_tmp)
            .env("TMP", &slot_a_tmp)
            .env("TMPDIR", &slot_a_tmp)
            .stdin(StdioMode::Null)
            .stdout(StdioMode::Piped)
            .stderr(StdioMode::Piped);

        let mut spawned = spawn(&spec, Some(&policy_a)).unwrap();
        let mut stdout = BufReader::new(spawned.stdout.take().unwrap());
        let mut stderr = spawned.stderr.take().unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(20), stdout.read_line(&mut line))
            .await
            .expect("Windows 隔离测试超时")
            .unwrap();
        let mut err_text = String::new();
        stderr.read_to_string(&mut err_text).await.unwrap();
        let status = spawned.wait().await.unwrap();
        assert!(
            status.success(),
            "沙盒子进程失败（{status}）：stdout={line:?}, stderr={err_text}"
        );
        assert_eq!(line.trim(), "WIN_SANDBOX_OK", "stderr={err_text}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn job_object_atomically_kills_process_tree_and_releases_exclusive_locks() {
        let root = test_dir("win-job-tree");
        restrict_path_to_current_user(&root).unwrap();
        let py = dev_python();

        for (case_idx, isolated, by_drop) in [(0, false, false), (1, true, false), (2, true, true)]
        {
            let slot = root.join(format!("case-{case_idx}"));
            let ro = slot.join("ro");
            let rw = slot.join("rw");
            std::fs::create_dir_all(&ro).unwrap();
            std::fs::create_dir_all(&rw).unwrap();

            let child_lock = rw.join("child_td.binlog");
            let grand_lock = rw.join("grand_td.binlog");
            let script = ro.join("tree_holder.py");
            std::fs::write(
                &script,
                format!(
                    r#"import ctypes, subprocess, sys, time
kernel32 = ctypes.windll.kernel32
kernel32.CreateFileW.argtypes = [
    ctypes.c_wchar_p, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p,
    ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p
]
kernel32.CreateFileW.restype = ctypes.c_void_p

if len(sys.argv) > 1 and sys.argv[1] == "grand":
    h = kernel32.CreateFileW({grand_lock:?}, 0xC0000000, 0, None, 2, 0x80, None)
    assert h not in (None, 0, ctypes.c_void_p(-1).value)
    print("GRAND_READY", flush=True)
    time.sleep(120)
else:
    h = kernel32.CreateFileW({child_lock:?}, 0xC0000000, 0, None, 2, 0x80, None)
    assert h not in (None, 0, ctypes.c_void_p(-1).value)
    gp = subprocess.Popen(
        [sys.executable, "-I", __file__, "grand"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    ready = gp.stdout.readline().strip()
    assert ready == "GRAND_READY", f"grandchild failed: {{gp.stderr.read()}}"
    print(f"TREE_READY:{{gp.pid}}", flush=True)
    time.sleep(120)
"#,
                    child_lock = child_lock.to_string_lossy(),
                    grand_lock = grand_lock.to_string_lossy(),
                ),
            )
            .unwrap();

            let mut policy = Policy::new();
            policy.allow_python_runtime(&py).unwrap();
            policy.allow_read_only_dir(&ro).allow_read_write_dir(&rw);

            let mut spec = SpawnSpec::new(&py);
            spec.current_dir(&rw)
                .args(["-I", "-X", "utf8"])
                .arg(&script)
                .env("TEMP", &rw)
                .env("TMP", &rw)
                .kill_on_drop(by_drop)
                .stdin(StdioMode::Null)
                .stdout(StdioMode::Piped)
                .stderr(StdioMode::Piped);

            let mut spawned = spawn(&spec, isolated.then_some(&policy)).unwrap();
            let mut stdout = BufReader::new(spawned.stdout.take().unwrap());
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(15), stdout.read_line(&mut line))
                .await
                .expect("等待子进程树就绪超时")
                .unwrap();
            if !line.trim().starts_with("TREE_READY:") {
                let mut err_out = String::new();
                if let Some(mut se) = spawned.stderr.take() {
                    let _ = se.read_to_string(&mut err_out).await;
                }
                panic!(
                    "case {case_idx} (isolated={isolated}) unexpected stdout={line:?}, stderr={err_out}"
                );
            }

            // 运行期间父子两个排他文件锁均不可被宿主以 share_mode(0) 打开
            for locked in [&child_lock, &grand_lock] {
                assert!(
                    std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .share_mode(0)
                        .open(locked)
                        .is_err(),
                    "运行中排他锁应生效：{}",
                    locked.display()
                );
            }

            if by_drop {
                drop(spawned);
            } else {
                spawned.terminate_tree(Duration::from_secs(5)).await;
            }

            // Job Object 终止后子进程与孙进程必须同步退出，排他文件锁立即可重新打开
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            for unlocked in [&child_lock, &grand_lock] {
                loop {
                    match std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .share_mode(0)
                        .open(unlocked)
                    {
                        Ok(_) => break,
                        Err(err) if std::time::Instant::now() < deadline => {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            let _ = err;
                        }
                        Err(err) => panic!(
                            "case {case_idx} (isolated={isolated}, by_drop={by_drop}) 未释放排他锁 {}：{err}",
                            unlocked.display()
                        ),
                    }
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handle_whitelist_blocks_leaked_host_handles_and_env_clear_retains_winsock() {
        let root = test_dir("win-handle-and-env");
        restrict_path_to_current_user(&root).unwrap();
        let py = dev_python();

        let host_secret = root.join("host_open_sqlite.db");
        std::fs::write(&host_secret, b"LEAKED_HANDLE_CONTENT").unwrap();
        let host_file = std::fs::OpenOptions::new()
            .read(true)
            .open(&host_secret)
            .unwrap();
        let raw_handle = host_file.as_raw_handle();
        // SAFETY: `raw_handle` 为当前测试进程打开的有效文件句柄，故意开启 `HANDLE_FLAG_INHERIT` 以验证 `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 阻断句柄泄露。
        let ok =
            unsafe { SetHandleInformation(raw_handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
        assert_ne!(ok, 0, "设置测试句柄可继承位失败");
        let raw_val = raw_handle as usize;

        // FILE_ID_INFO 由 64 位卷序列号和 128 位文件 ID 组成。子进程可能将同一编号分配给其他文件。
        const FILE_ID_INFO_CLASS: u32 = 18;
        let mut host_id = [0u64; 3];
        // SAFETY: host_file 在查询期间保持打开，host_id 是与 FILE_ID_INFO 大小和对齐一致的独占缓冲区。
        let ok = unsafe {
            GetFileInformationByHandleEx(
                raw_handle,
                FILE_ID_INFO_CLASS,
                host_id.as_mut_ptr().cast(),
                std::mem::size_of_val(&host_id) as u32,
            )
        };
        assert_ne!(
            ok,
            0,
            "查询宿主文件 ID 失败：{}",
            std::io::Error::last_os_error()
        );

        let tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp_port = tcp_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = tcp_listener.accept().await {
                    let _ = stream.write_all(b"ok").await;
                }
            }
        });

        for isolated in [false, true] {
            let rw = root.join(if isolated { "rw-iso" } else { "rw-plain" });
            std::fs::create_dir_all(&rw).unwrap();
            let mut policy = Policy::new();
            policy.allow_python_runtime(&py).unwrap();
            policy.allow_read_write_dir(&rw);

            let probe_code = format!(
                r#"import ctypes, msvcrt, os, socket, sys
assert os.environ.get("ONLY_THIS") == "1"
assert "CARGO_PKG_NAME" not in os.environ
assert "SystemRoot" in os.environ or "SYSTEMROOT" in os.environ

kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
kernel32.GetFileType.argtypes = [ctypes.c_void_p]
kernel32.GetFileType.restype = ctypes.c_uint32
kernel32.GetFileInformationByHandleEx.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_void_p, ctypes.c_uint32]
kernel32.GetFileInformationByHandleEx.restype = ctypes.c_int

def file_id(handle):
    info = (ctypes.c_uint64 * 3)()
    if not kernel32.GetFileInformationByHandleEx(handle, {FILE_ID_INFO_CLASS}, info, ctypes.sizeof(info)):
        raise ctypes.WinError(ctypes.get_last_error())
    return list(info)

host_id = {host_id:?}
ctypes.set_last_error(0)
ft = kernel32.GetFileType({raw_val})
if ft == 0:
    err = ctypes.get_last_error()
    if err != 6:  # ERROR_INVALID_HANDLE
        raise ctypes.WinError(err)
elif ft == 1:  # FILE_TYPE_DISK
    assert file_id({raw_val}) != host_id, "子进程继承了宿主测试文件句柄 {raw_val:#x}"
else:
    assert ft in (2, 3), f"未知句柄类型 {{ft}}"

# 普通进程可按路径重新打开同一文件，验证父子进程取得的文件标识一致。
if len(sys.argv) == 2:
    with open(sys.argv[1], "rb") as reference:
        assert file_id(msvcrt.get_osfhandle(reference.fileno())) == host_id

with socket.create_connection(("127.0.0.1", {tcp_port}), timeout=5) as s:
    assert s.recv(2) == b"ok"
print("HANDLE_ENV_OK")
"#
            );

            let mut spec = SpawnSpec::new(&py);
            spec.current_dir(&rw)
                .env_clear()
                .env("ONLY_THIS", "1")
                .env("TEMP", &rw)
                .env("TMP", &rw)
                .args(["-I", "-c", &probe_code])
                .stdout(StdioMode::Piped)
                .stderr(StdioMode::Piped);
            if !isolated {
                spec.arg(&host_secret);
            }

            let mut spawned = spawn(&spec, isolated.then_some(&policy)).unwrap();
            let mut out = String::new();
            let mut err = String::new();
            spawned
                .stdout
                .take()
                .unwrap()
                .read_to_string(&mut out)
                .await
                .unwrap();
            spawned
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .await
                .unwrap();
            let status = spawned.wait().await.unwrap();
            assert!(
                status.success(),
                "isolated={isolated} 失败：stdout={out:?}, stderr={err}"
            );
            assert_eq!(out.trim(), "HANDLE_ENV_OK");
        }
        drop(host_file);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn portable_ntfs_layout_and_non_acl_volume_detection_are_honest() {
        let portable_root = test_dir("win-portable-app");
        let portable_data = portable_root.join("data");
        std::fs::create_dir_all(&portable_data).unwrap();
        restrict_path_to_current_user(&portable_data).unwrap();
        assert_eq!(
            support_for_path(&portable_data),
            Support::Supported(Backend::WindowsRestrictedToken)
        );

        let non_acl_candidate = std::env::var_os("SOLEN_TEST_NON_ACL_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                let prl = PathBuf::from(r"\\Mac\Home");
                prl.is_dir().then_some(prl)
            });
        if let Some(non_acl_dir) = non_acl_candidate {
            assert_eq!(
                support_for_path(&non_acl_dir),
                Support::Unsupported(UnsupportedReason::FilesystemLacksAcls),
                "非持久 ACL 卷 {} 必须如实报告 FilesystemLacksAcls",
                non_acl_dir.display()
            );

            let py = dev_python();
            let mut policy = Policy::new();
            policy.allow_python_runtime(&py).unwrap();
            policy.allow_read_write_dir(&non_acl_dir);
            let spec = SpawnSpec::new(&py);
            let res = spawn(&spec, Some(&policy));
            assert!(
                matches!(
                    res,
                    Err(SpawnError::Sandbox(Error::Unsupported(
                        UnsupportedReason::FilesystemLacksAcls
                    )))
                ),
                "可写目录位于无 ACL 卷上时必须拒绝伪装隔离"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unprivileged_ntfs_junction_escape_is_blocked_and_cui_grandchild_has_no_visible_console()
     {
        let root = test_dir("win-junction-and-console");
        restrict_path_to_current_user(&root).unwrap();
        let py = dev_python();

        let ro_dir = root.join("plugin");
        let slot_cache = root.join("cache");
        let clean_slot = root.join("clean-slot");
        let victim_dir = root.join("host-victim");
        for d in [&ro_dir, &slot_cache, &clean_slot, &victim_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        restrict_path_to_current_user(&victim_dir).unwrap();
        let victim_secret = victim_dir.join("secret.txt");
        std::fs::write(&victim_secret, b"HOST_PRIVATE_SECRET").unwrap();
        restrict_path_to_current_user(&victim_secret).unwrap();

        let leaf_junction = slot_cache.join("staging").join("task-99");
        let mid_junction = slot_cache.join("staging-mid");
        let nested_trap = slot_cache.join("nested-trap");
        let mkdtemp_parent = slot_cache.join("mkdtemp-parent");
        let mkdtemp_trap = mkdtemp_parent.join("trap");
        let victim_open_dir = root.join("victim-open");
        std::fs::create_dir_all(&victim_open_dir).unwrap();

        // 1. 第一层验证（沙盒内进程）：
        //    (a) 核验受限主令牌 + Low IL 下直接调用 FSCTL_SET_REPARSE_POINT 被 Windows 11 内核拒绝 (ERROR_ACCESS_DENIED=5)；
        //    (b) 核验 CREATE_NO_WINDOW 下自身与默认 creationflags=0 的 CUI 孙进程均无可见控制台黑框。
        let sandbox_probe = ro_dir.join("sandbox_junction_and_console.py");
        std::fs::write(
            &sandbox_probe,
            format!(
                r#"import ctypes, struct, subprocess, sys
from pathlib import Path

kernel32 = ctypes.windll.kernel32
user32 = ctypes.windll.user32

kernel32.CreateFileW.argtypes = [
    ctypes.c_wchar_p, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p,
    ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p
]
kernel32.CreateFileW.restype = ctypes.c_void_p
kernel32.DeviceIoControl.argtypes = [
    ctypes.c_void_p, ctypes.c_uint32, ctypes.c_void_p, ctypes.c_uint32,
    ctypes.c_void_p, ctypes.c_uint32, ctypes.POINTER(ctypes.c_uint32), ctypes.c_void_p
]
kernel32.DeviceIoControl.restype = ctypes.c_int
kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
kernel32.GetConsoleWindow.restype = ctypes.c_void_p

def try_make_junction(link_dir: Path, target_dir: Path) -> tuple[int, int]:
    link_dir.parent.mkdir(parents=True, exist_ok=True)
    link_dir.mkdir(exist_ok=True)
    subst = ("\\??\\" + str(target_dir)).encode("utf-16-le")
    prt = str(target_dir).encode("utf-16-le")
    payload = struct.pack("<HHHH", 0, len(subst), len(subst) + 2, len(prt)) + subst + b"\x00\x00" + prt + b"\x00\x00"
    buf = struct.pack("<IHH", 0xA0000003, len(payload), 0) + payload
    h = kernel32.CreateFileW(str(link_dir), 0x40000000, 0, None, 3, 0x02200000, None)
    assert h not in (None, 0, ctypes.c_void_p(-1).value), f"open dir failed: {{ctypes.GetLastError()}}"
    ret_bytes = ctypes.c_uint32(0)
    ok = kernel32.DeviceIoControl(h, 0x000900A4, buf, len(buf), None, 0, ctypes.byref(ret_bytes), None)
    err = ctypes.GetLastError()
    kernel32.CloseHandle(h)
    return ok, err

probe_j = Path({slot_cache:?}) / "in_sandbox_junc_attempt"
ok_sbx, err_sbx = try_make_junction(probe_j, Path({victim_dir:?}))
if ok_sbx == 0:
    assert err_sbx == 5, f"预期内核拒绝受限令牌设置重解析点 (ERROR_ACCESS_DENIED=5)，实际: {{err_sbx}}"
    probe_j.rmdir()

# 核验 CREATE_NO_WINDOW 下自身与默认 creationflags=0 的 CUI 孙进程均无可见控制台窗口
own_cw = kernel32.GetConsoleWindow()
if own_cw:
    assert user32.IsWindowVisible(own_cw) == 0, "沙盒子进程自身的控制台窗口不应可见"

gp = subprocess.Popen(
    [
        sys.executable, "-I", "-c",
        "import ctypes; k=ctypes.windll.kernel32; u=ctypes.windll.user32; "
        "k.GetConsoleWindow.restype=ctypes.c_void_p; cw=k.GetConsoleWindow(); "
        "vis=(u.IsWindowVisible(cw) if cw else 0); print(f'GRAND_VIS={{vis}}', flush=True)"
    ],
    stdin=subprocess.DEVNULL,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
)
out, err_s = gp.communicate(timeout=10)
assert gp.returncode == 0, f"CUI 孙进程失败: {{err_s}}"
assert out.strip() == "GRAND_VIS=0", f"CUI 孙进程出现了可见控制台黑框: {{out!r}}"
print("SANDBOX_PROBE_AND_NO_WINDOW_OK", flush=True)
"#,
                slot_cache = slot_cache.to_string_lossy(),
                victim_dir = victim_dir.to_string_lossy(),
            ),
        )
        .unwrap();

        let mut policy1 = Policy::new();
        policy1.allow_python_runtime(&py).unwrap();
        policy1
            .allow_read_only_dir(&ro_dir)
            .allow_read_write_dir(&slot_cache);
        let mut spec1 = SpawnSpec::new(&py);
        spec1
            .current_dir(&slot_cache)
            .args(["-I", "-X", "utf8"])
            .arg(&sandbox_probe)
            .env("TEMP", &slot_cache)
            .env("TMP", &slot_cache)
            .stdin(StdioMode::Null)
            .stdout(StdioMode::Piped)
            .stderr(StdioMode::Piped);
        let mut child1 = spawn(&spec1, Some(&policy1)).unwrap();
        let mut out1 = String::new();
        let mut err1 = String::new();
        child1
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out1)
            .await
            .unwrap();
        child1
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err1)
            .await
            .unwrap();
        let st1 = child1.wait().await.unwrap();
        assert!(
            st1.success(),
            "沙盒内探测与无黑框核验失败: out={out1:?}, err={err1}"
        );
        assert_eq!(out1.trim(), "SANDBOX_PROBE_AND_NO_WINDOW_OK");

        // 2. 第二层验证（模拟同用户 Medium IL 未隔离进程/历史残留无特权预置真实 NTFS Junction）：
        //    普通非管理员 Medium IL 进程无需任何特权即可成功创建 IO_REPARSE_TAG_MOUNT_POINT Junction，核验宿主所有沙盒路径入口均严格拦截。
        let stage_junc_script = ro_dir.join("stage_real_junctions.py");
        std::fs::write(
            &stage_junc_script,
            format!(
                r#"import ctypes, shutil, struct, tempfile
from pathlib import Path

kernel32 = ctypes.windll.kernel32
kernel32.CreateFileW.argtypes = [
    ctypes.c_wchar_p, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p,
    ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p
]
kernel32.CreateFileW.restype = ctypes.c_void_p
kernel32.DeviceIoControl.argtypes = [
    ctypes.c_void_p, ctypes.c_uint32, ctypes.c_void_p, ctypes.c_uint32,
    ctypes.c_void_p, ctypes.c_uint32, ctypes.POINTER(ctypes.c_uint32), ctypes.c_void_p
]
kernel32.DeviceIoControl.restype = ctypes.c_int
kernel32.CloseHandle.argtypes = [ctypes.c_void_p]

def make_junction(link_dir: Path, target_dir: Path) -> None:
    link_dir.parent.mkdir(parents=True, exist_ok=True)
    link_dir.mkdir(exist_ok=True)
    subst = ("\\??\\" + str(target_dir)).encode("utf-16-le")
    prt = str(target_dir).encode("utf-16-le")
    payload = struct.pack("<HHHH", 0, len(subst), len(subst) + 2, len(prt)) + subst + b"\x00\x00" + prt + b"\x00\x00"
    buf = struct.pack("<IHH", 0xA0000003, len(payload), 0) + payload
    h = kernel32.CreateFileW(str(link_dir), 0x40000000, 0, None, 3, 0x02200000, None)
    assert h not in (None, 0, ctypes.c_void_p(-1).value), f"open junction dir failed: {{ctypes.GetLastError()}}"
    ret_bytes = ctypes.c_uint32(0)
    ok = kernel32.DeviceIoControl(h, 0x000900A4, buf, len(buf), None, 0, ctypes.byref(ret_bytes), None)
    err = ctypes.GetLastError()
    kernel32.CloseHandle(h)
    assert ok != 0, f"Medium IL FSCTL_SET_REPARSE_POINT failed: {{err}}"

victim = Path({victim_dir:?})
victim_open = Path({victim_open_dir:?})
tmp_sub = Path(tempfile.mkdtemp(dir={root:?}))
make_junction(tmp_sub / "trap", victim_open)
shutil.move(str(tmp_sub), str(Path({mkdtemp_parent:?})))
assert (Path({mkdtemp_trap:?})).exists()
for j in [Path({leaf_junction:?}), Path({mid_junction:?}), Path({nested_trap:?})]:
    make_junction(j, victim)
    assert (j / "secret.txt").is_file(), f"Junction {{j}} 未生效"
print("REAL_JUNCTIONS_CREATED", flush=True)
"#,
                root = root.to_string_lossy(),
                victim_dir = victim_dir.to_string_lossy(),
                victim_open_dir = victim_open_dir.to_string_lossy(),
                mkdtemp_parent = mkdtemp_parent.to_string_lossy(),
                mkdtemp_trap = mkdtemp_trap.to_string_lossy(),
                leaf_junction = leaf_junction.to_string_lossy(),
                mid_junction = mid_junction.to_string_lossy(),
                nested_trap = nested_trap.to_string_lossy(),
            ),
        )
        .unwrap();
        let mut stage_spec = SpawnSpec::new(&py);
        stage_spec
            .args(["-I", "-X", "utf8"])
            .arg(&stage_junc_script)
            .stdout(StdioMode::Piped)
            .stderr(StdioMode::Piped);
        let mut stage_child = spawn(&stage_spec, None).unwrap();
        let mut stage_out = String::new();
        let mut stage_err = String::new();
        stage_child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stage_out)
            .await
            .unwrap();
        stage_child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stage_err)
            .await
            .unwrap();
        assert!(
            stage_child.wait().await.unwrap().success(),
            "预置真实 NTFS Junction 失败: out={stage_out:?}, err={stage_err}"
        );
        assert_eq!(stage_out.trim(), "REAL_JUNCTIONS_CREATED");

        // 2. 向量 A：将叶节点 NTFS Junction 作为可写目录传入沙盒，宿主必须以 InvalidPath 拒绝且绝不改写 victim_dir DACL
        let mut policy_leaf = Policy::new();
        policy_leaf.allow_python_runtime(&py).unwrap();
        policy_leaf
            .allow_read_only_dir(&ro_dir)
            .allow_read_write_dir(&slot_cache)
            .allow_read_write_dir(&leaf_junction);
        let res_leaf = spawn(&spec1, Some(&policy_leaf));
        assert!(
            matches!(
                res_leaf,
                Err(SpawnError::Sandbox(Error::InvalidPath { .. }))
            ),
            "叶节点 NTFS Junction 必须被拒绝，实际：{res_leaf:?}"
        );

        // 3. 向量 B：中间目录 mid_junction 为指向 victim_dir 的 Junction（其下存在普通子目录或验证 verify_no_reparse_under / ensure_verified_dir）
        let sub_under_victim = victim_dir.join("task-100");
        std::fs::create_dir_all(&sub_under_victim).unwrap();
        restrict_path_to_current_user(&sub_under_victim).unwrap();
        let through_mid = mid_junction.join("task-100");
        assert!(
            solen_sandbox::verify_no_reparse_under(&slot_cache, &through_mid).is_err(),
            "verify_no_reparse_under 必须拦截中间路径分量的 NTFS Junction"
        );
        assert!(
            solen_sandbox::ensure_verified_dir(&[slot_cache.as_path()], &through_mid).is_err(),
            "ensure_verified_dir 必须拦截中间路径分量的 NTFS Junction"
        );
        let mut policy_mid = Policy::new();
        policy_mid.allow_python_runtime(&py).unwrap();
        policy_mid
            .allow_read_only_dir(&ro_dir)
            .allow_read_write_dir(&slot_cache)
            .allow_read_write_dir(&through_mid);
        let res_mid = spawn(&spec1, Some(&policy_mid));
        assert!(
            matches!(res_mid, Err(SpawnError::Sandbox(Error::InvalidPath { .. }))),
            "经中间 Junction 穿透的可写子目录必须被拒绝，实际：{res_mid:?}"
        );

        // 3b. 向量 B2：slot_cache 顶层已命中快路径时，其内部慢路径修补子目录 mkdtemp-parent 内的 Junction 必须先被 verify_dir_tree_no_reparse 拦截，绝不向 victim_open_dir 刷入 slot_sid 或 Low IL
        let mut spec_same = SpawnSpec::new(&py);
        spec_same.args(["-I", "-c", "print('x')"]);
        let res_same = spawn(&spec_same, Some(&policy1));
        assert!(
            matches!(
                res_same,
                Err(SpawnError::Sandbox(Error::InvalidPath { .. }))
            ),
            "已初始化槽内的受保护子目录携带 Junction 时必须先于 SetNamedSecurityInfoW 被拦截，实际：{res_same:?}"
        );

        // 4. 向量 C：槽目录改名（模拟 ephemeral 转正到新账号槽，触发慢路径重刷继承 ACL），但子树内含 nested_trap Junction
        assert!(
            solen_sandbox::verify_dir_tree_no_reparse(&slot_cache).is_err(),
            "verify_dir_tree_no_reparse 必须检出槽子树内的 NTFS Junction"
        );
        let promoted_slot = root.join("promoted-account-slot");
        std::fs::rename(&slot_cache, &promoted_slot).unwrap();
        let mut policy_promoted = Policy::new();
        policy_promoted.allow_python_runtime(&py).unwrap();
        policy_promoted
            .allow_read_only_dir(&ro_dir)
            .allow_read_write_dir(&promoted_slot);
        let mut spec_prom = SpawnSpec::new(&py);
        spec_prom.args(["-I", "-c", "print('x')"]);
        let res_prom = spawn(&spec_prom, Some(&policy_promoted));
        assert!(
            matches!(
                res_prom,
                Err(SpawnError::Sandbox(Error::InvalidPath { .. }))
            ),
            "含子目录 Junction 的槽在慢路径重刷 ACL 前必须被拦截，实际：{res_prom:?}"
        );

        // 5. 终极校验：再启动一个干净沙盒进程，确认 victim_dir 与 secret.txt 依然受保护（未被宿主误刷 DACL 或降为 Low IL）
        let verify_script = ro_dir.join("verify_victim_intact.py");
        std::fs::write(
            &verify_script,
            format!(
                r#"import os
from pathlib import Path
v = Path({victim_dir:?})
vo = Path({victim_open_dir:?})
s = Path({victim_secret:?})
for fn in (lambda: os.listdir(v), lambda: s.read_bytes(), lambda: (v / "pwn").write_text("x"), lambda: (vo / "pwn").write_text("x")):
    try:
        fn()
        raise AssertionError("victim_dir 权限已被破坏！")
    except PermissionError:
        pass
print("VICTIM_INTACT_OK", flush=True)
"#,
                victim_dir = victim_dir.to_string_lossy(),
                victim_open_dir = victim_open_dir.to_string_lossy(),
                victim_secret = victim_secret.to_string_lossy(),
            ),
        )
        .unwrap();
        let mut policy_clean = Policy::new();
        policy_clean.allow_python_runtime(&py).unwrap();
        policy_clean
            .allow_read_only_dir(&ro_dir)
            .allow_read_write_dir(&clean_slot);
        let mut spec_clean = SpawnSpec::new(&py);
        spec_clean
            .current_dir(&clean_slot)
            .args(["-I", "-X", "utf8"])
            .arg(&verify_script)
            .stdin(StdioMode::Null)
            .stdout(StdioMode::Piped)
            .stderr(StdioMode::Piped);
        let mut child_clean = spawn(&spec_clean, Some(&policy_clean)).unwrap();
        let mut out_clean = String::new();
        child_clean
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out_clean)
            .await
            .unwrap();
        assert!(child_clean.wait().await.unwrap().success());
        assert_eq!(out_clean.trim(), "VICTIM_INTACT_OK");
        assert_eq!(
            std::fs::read(&victim_secret).unwrap(),
            b"HOST_PRIVATE_SECRET"
        );
    }

    #[tokio::test]
    async fn pre_populated_site_dir_with_protected_mkdtemp_subdirs_is_readable() {
        let py = dev_python();
        let root = test_dir("protected-site-subdir");
        let site_dir = root.join("site");
        let pkg_dir = root.join("pkg");
        let data_dir = root.join("data");
        std::fs::create_dir_all(&site_dir).unwrap();
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();

        // 1. 先以 site_dir 运行一次，使 site_dir 顶层已带 sandbox_sid（验证后续迁入子目录不会因顶层快路径被跳过）
        let mut policy = Policy::new();
        policy.allow_python_runtime(&py).unwrap();
        policy
            .allow_read_only_dir(&pkg_dir)
            .allow_read_map_dir(&site_dir)
            .allow_read_write_dir(&data_dir);

        let mut warmup = SpawnSpec::new(&py);
        warmup
            .current_dir(&data_dir)
            .args(["-I", "-c", "print('WARMUP_OK')"])
            .stdin(StdioMode::Null)
            .stdout(StdioMode::Piped)
            .stderr(StdioMode::Piped);
        assert!(
            spawn(&warmup, Some(&policy))
                .unwrap()
                .wait()
                .await
                .unwrap()
                .success()
        );

        // 2. 用 Python 宿主进程的 tempfile.mkdtemp(0o700) + shutil.move 构造并迁入带 SE_DACL_PROTECTED 与 OWNER RIGHTS 的子包
        let prep_status = std::process::Command::new(&py)
            .current_dir(&root)
            .args([
                "-I",
                "-c",
                r#"
import pathlib, shutil, sys, tempfile
site = pathlib.Path(sys.argv[1])
tmp = pathlib.Path(tempfile.mkdtemp(dir=sys.argv[2]))
pkg = tmp / "demo_dep"
sub = pkg / "sub"
sub.mkdir(parents=True)
(pkg / "__init__.py").write_text("from .sub import helper\nTOKEN = 'wheel-ok-42'\n", encoding="utf-8")
(sub / "__init__.py").write_text("", encoding="utf-8")
(sub / "helper.py").write_text("VALUE = 99\n", encoding="utf-8")
shutil.move(str(pkg), str(site / "demo_dep"))
tmp.rmdir()
"#,
            ])
            .arg(&site_dir)
            .arg(&root)
            .status()
            .unwrap();
        assert!(prep_status.success());

        // 3. 在沙盒内导入 demo_dep 与 demo_dep.sub.helper，确认绝不退化为 PEP 420 空命名空间包
        let entry = pkg_dir.join("main.py");
        std::fs::write(
            &entry,
            r#"
import sys
sys.path.insert(0, sys.argv[1])
import demo_dep
assert demo_dep.__file__ is not None, demo_dep
assert demo_dep.TOKEN == "wheel-ok-42"
assert demo_dep.helper.VALUE == 99
print("PROTECTED_SITE_OK", flush=True)
"#,
        )
        .unwrap();

        let mut run = SpawnSpec::new(&py);
        run.current_dir(&data_dir)
            .args(["-I", "-X", "utf8"])
            .arg(&entry)
            .arg(&site_dir)
            .stdin(StdioMode::Null)
            .stdout(StdioMode::Piped)
            .stderr(StdioMode::Piped);
        let child = spawn(&run, Some(&policy)).unwrap();
        let out = child.wait_with_output().await.unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "导入受保护迁入包失败：status={:?} stdout={stdout} stderr={stderr}",
            out.status
        );
        assert_eq!(stdout.trim(), "PROTECTED_SITE_OK");

        // 4. 嵌套 extra_rw_dirs（cache + cache/staging/task-1）随后以不含 extra_rw_dirs 的同槽 cleanup 进程访问时，不得因 SE_DACL_PROTECTED 抹除父 cache_sid
        let cache_dir = root.join("cache");
        let task_stage = cache_dir.join("staging/task-1");
        std::fs::create_dir_all(&task_stage).unwrap();
        let mut policy_task = Policy::new();
        policy_task.allow_python_runtime(&py).unwrap();
        policy_task
            .allow_read_write_dir(&cache_dir)
            .allow_read_write_dir(&task_stage);
        let mut write_stage = SpawnSpec::new(&py);
        write_stage
            .current_dir(&cache_dir)
            .args([
                "-I",
                "-c",
                "import pathlib, sys; (pathlib.Path(sys.argv[1]) / 'part.bin').write_bytes(b'part')",
            ])
            .arg(&task_stage)
            .stdin(StdioMode::Null)
            .stdout(StdioMode::Piped)
            .stderr(StdioMode::Piped);
        assert!(
            spawn(&write_stage, Some(&policy_task))
                .unwrap()
                .wait()
                .await
                .unwrap()
                .success()
        );

        let mut policy_cleanup = Policy::new();
        policy_cleanup.allow_python_runtime(&py).unwrap();
        policy_cleanup.allow_read_write_dir(&cache_dir);
        let mut cleanup_stage = SpawnSpec::new(&py);
        cleanup_stage
            .current_dir(&cache_dir)
            .args([
                "-I",
                "-c",
                "import pathlib, shutil, sys; p = pathlib.Path(sys.argv[1]); assert (p / 'part.bin').read_bytes() == b'part'; shutil.rmtree(p); print('CLEANUP_OK')",
            ])
            .arg(&task_stage)
            .stdin(StdioMode::Null)
            .stdout(StdioMode::Piped)
            .stderr(StdioMode::Piped);
        let clean_out = spawn(&cleanup_stage, Some(&policy_cleanup))
            .unwrap()
            .wait_with_output()
            .await
            .unwrap();
        assert!(
            clean_out.status.success(),
            "同槽 cleanup 删除嵌套 staging 失败：{}",
            String::from_utf8_lossy(&clean_out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&clean_out.stdout).trim(),
            "CLEANUP_OK"
        );
    }
}
