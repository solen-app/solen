//! 操作系统级子进程沙盒隔离集成测试（macOS Seatbelt + disclaim、Linux Landlock）。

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
