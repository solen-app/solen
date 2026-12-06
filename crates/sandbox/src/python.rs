//! Python 运行时最小白名单路径推导。
//!
//! 兼容随应用分发的独立 Python（`<dir>/python/bin/python3`）、`uv` / `venv` 虚拟环境（`pyvenv.cfg` + 软链接）
//! 以及系统或包管理器安装的解释器，同时严格避免将 `/`、`/usr`、`/usr/local`、`/opt/homebrew` 等共享目录整棵放行。

use std::path::{Path, PathBuf};

use crate::{Error, Policy};

/// 绝不整棵作为 Python 安装前缀放行的系统或用户共享根目录。
const SHARED_PREFIXES: &[&str] = &[
    "/",
    "/bin",
    "/sbin",
    "/usr",
    "/usr/bin",
    "/usr/local",
    "/opt",
    "/opt/homebrew",
    "/opt/local",
    "/home",
    "/Users",
    "/var",
    "/private",
    "/private/var",
    "/tmp",
    "/private/tmp",
];

pub(crate) fn collect_python_paths(python_bin: &Path, policy: &mut Policy) -> Result<(), Error> {
    let abs_bin = std::path::absolute(python_bin).map_err(|source| Error::Io {
        action: "规整 Python 路径",
        path: python_bin.to_path_buf(),
        source,
    })?;
    let real_bin = std::fs::canonicalize(&abs_bin).map_err(|source| Error::Io {
        action: "解析 Python 可执行文件",
        path: abs_bin.clone(),
        source,
    })?;

    policy.allow_exec_file(&abs_bin);
    if real_bin != abs_bin {
        policy.allow_exec_file(&real_bin);
    }

    if let Some((venv_root, cfg_path)) = find_pyvenv_cfg(&abs_bin) {
        policy.allow_read_exec_dir(&venv_root);
        if let Ok(real_venv) = std::fs::canonicalize(&venv_root)
            && real_venv != venv_root
        {
            policy.allow_read_exec_dir(real_venv);
        }
        if let Ok(cfg_text) = std::fs::read_to_string(&cfg_path)
            && let Some(home_dir) = parse_pyvenv_home(&cfg_text, &venv_root)
            && let Ok(real_home) = std::fs::canonicalize(&home_dir)
        {
            add_interpreter_bin_dir(&real_home, policy);
        }
    }

    if let Some(real_parent) = real_bin.parent() {
        add_interpreter_bin_dir(real_parent, policy);
    }

    #[cfg(target_os = "macos")]
    add_macos_system_or_brew_python_deps(&real_bin, policy);

    Ok(())
}

fn find_pyvenv_cfg(abs_bin: &Path) -> Option<(PathBuf, PathBuf)> {
    let bin_dir = abs_bin.parent()?;
    let direct = bin_dir.join("pyvenv.cfg");
    if direct.is_file() {
        return Some((bin_dir.to_path_buf(), direct));
    }
    let parent = bin_dir.parent()?;
    let upper = parent.join("pyvenv.cfg");
    if upper.is_file() {
        return Some((parent.to_path_buf(), upper));
    }
    None
}

fn parse_pyvenv_home(cfg_text: &str, venv_root: &Path) -> Option<PathBuf> {
    for line in cfg_text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("home") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                let candidate = Path::new(trimmed);
                return Some(if candidate.is_absolute() {
                    candidate.to_path_buf()
                } else {
                    venv_root.join(candidate)
                });
            }
        }
    }
    None
}

fn add_interpreter_bin_dir(bin_dir: &Path, policy: &mut Policy) {
    let is_bin_subdir = bin_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "bin" || n.eq_ignore_ascii_case("scripts"));
    let prefix = if is_bin_subdir {
        bin_dir.parent().unwrap_or(bin_dir)
    } else {
        bin_dir
    };

    if is_shared_prefix(prefix) {
        add_narrow_stdlib_under_shared_prefix(prefix, policy);
        return;
    }

    let looks_like_python_prefix = prefix.join("lib").is_dir()
        || prefix.join("lib64").is_dir()
        || prefix.join("Lib").is_dir()
        || prefix.join("DLLs").is_dir()
        || prefix.join("Python").is_file();
    if looks_like_python_prefix {
        policy.allow_read_exec_dir(prefix);
    }
}

/// macOS 专属补充规则：
/// 1. `/usr/bin/python3` 为链接 `libxcselect` 的存根，需读取 `/private/var/select` 与激活开发者目录下的 `libxcrun`、`SDKs` 及目标解释器；
/// 2. Homebrew 安装的 Python（位于 `/opt/homebrew/Cellar/...` 或 `/usr/local/Cellar/...`）其 `_ssl`、`_lzma` 等标准库扩展动态链接至
///    同前缀的 `opt`/`Cellar`/`lib` 并读取 `etc/ca-certificates`、`etc/openssl@3`，仅开放只读与动态库映射而不开放 `bin` 目录命令执行。
#[cfg(target_os = "macos")]
fn add_macos_system_or_brew_python_deps(real_bin: &Path, policy: &mut Policy) {
    if real_bin == Path::new("/usr/bin/python3") {
        for link_dir in ["/private/var/select", "/private/var/db/xcode_select_link"] {
            let p = Path::new(link_dir);
            if p.exists() {
                policy.allow_read_only_dir(p);
            }
        }
        let mut dev_dirs = Vec::new();
        if let Some(env_dev) = std::env::var_os("DEVELOPER_DIR") {
            dev_dirs.push(PathBuf::from(env_dev));
        }
        if let Ok(target) = std::fs::read_link("/var/select/developer_dir") {
            dev_dirs.push(target);
        }
        dev_dirs.push(PathBuf::from("/Library/Developer/CommandLineTools"));
        dev_dirs.push(PathBuf::from("/Applications/Xcode.app/Contents/Developer"));

        for dev in dev_dirs {
            if !dev.is_dir() {
                continue;
            }
            let dev_py = dev.join("usr/bin/python3");
            if dev_py.is_file() {
                policy.allow_exec_file(&dev_py);
                if let Ok(real_dev_py) = std::fs::canonicalize(&dev_py) {
                    policy.allow_exec_file(&real_dev_py);
                    if let Some(parent) = real_dev_py.parent() {
                        add_interpreter_bin_dir(parent, policy);
                    }
                }
            }
            let usr_lib = dev.join("usr/lib");
            if usr_lib.is_dir() {
                policy.allow_read_map_dir(usr_lib);
            }
            let sdks = dev.join("SDKs");
            if sdks.is_dir() {
                policy.allow_read_only_dir(sdks);
            }
            let fw = dev.join("Library/Frameworks/Python3.framework");
            if fw.is_dir() {
                policy.allow_read_exec_dir(fw);
            }
        }
    }

    for brew_root in [Path::new("/opt/homebrew"), Path::new("/usr/local")] {
        if real_bin.starts_with(brew_root.join("Cellar")) {
            for map_sub in ["Cellar", "opt", "lib"] {
                let d = brew_root.join(map_sub);
                if d.is_dir() {
                    policy.allow_read_map_dir(d);
                }
            }
            for cert_sub in ["etc/ca-certificates", "etc/openssl@3", "etc/openssl@1.1"] {
                let d = brew_root.join(cert_sub);
                if d.exists() {
                    policy.allow_read_only_dir(d);
                }
            }
        }
    }
}

fn is_shared_prefix(prefix: &Path) -> bool {
    let Some(s) = prefix.to_str() else {
        return false;
    };
    let trimmed = if s.len() > 1 {
        s.trim_end_matches('/')
    } else {
        s
    };
    SHARED_PREFIXES.contains(&trimmed)
}

/// 当解释器直接位于 `/usr/local`、`/opt/homebrew` 等共享前缀下时，只精确放行其 `lib/python*`、`lib/libpython*`
/// 与 `Frameworks/Python*.framework`，不放行该前缀下的 `bin` 目录。
fn add_narrow_stdlib_under_shared_prefix(prefix: &Path, policy: &mut Policy) {
    for lib_name in ["lib", "lib64"] {
        let lib_dir = prefix.join(lib_name);
        let Ok(entries) = std::fs::read_dir(&lib_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with("python3") && path.is_dir() {
                policy.allow_read_map_dir(path);
            } else if name.starts_with("libpython3") && path.is_file() {
                policy.allow_exec_file(path);
            }
        }
    }
    let frameworks = prefix.join("Frameworks");
    if let Ok(entries) = std::fs::read_dir(&frameworks) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("Python") && n.ends_with(".framework"))
                && path.is_dir()
            {
                policy.allow_read_exec_dir(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hs-dlx-sandbox-py-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn standalone_and_venv_python_collect_isolated_prefixes_without_widening_shared_roots() {
        let dir = temp_test_dir("prefixes");

        // 1. 独立打包的 Python 目录结构：<dir>/standalone/python/bin/python3 + lib/python3.13
        let py_root = dir.join("standalone/python");
        std::fs::create_dir_all(py_root.join("bin")).unwrap();
        std::fs::create_dir_all(py_root.join("lib/python3.13")).unwrap();
        let py_bin = py_root.join("bin/python3");
        std::fs::write(&py_bin, b"stub").unwrap();

        let mut policy = Policy::new();
        policy.allow_python_runtime(&py_bin).unwrap();
        let canonical_root = std::fs::canonicalize(&py_root).unwrap();
        assert!(policy.read_exec_dirs.contains(&canonical_root));

        // 2. 带 pyvenv.cfg 的虚拟环境指向 base 解释器目录
        let venv = dir.join("venv");
        std::fs::create_dir_all(venv.join("bin")).unwrap();
        std::fs::write(
            venv.join("pyvenv.cfg"),
            format!(
                "home = {}\nversion_info = 3.13\n",
                py_root.join("bin").display()
            ),
        )
        .unwrap();
        let venv_py = venv.join("bin/python");
        std::fs::write(&venv_py, b"venv-stub").unwrap();

        let mut venv_policy = Policy::new();
        venv_policy.allow_python_runtime(&venv_py).unwrap();
        let canonical_venv = std::fs::canonicalize(&venv).unwrap();
        assert!(
            venv_policy.read_exec_dirs.contains(&canonical_root),
            "{:?}",
            venv_policy.read_exec_dirs
        );
        assert!(
            venv_policy
                .read_exec_dirs
                .iter()
                .any(|p| p == &venv || p == &canonical_venv)
        );

        // 3. 共享根目录判定：绝不将 `/`、`/usr`、`/usr/local`、`/opt/homebrew` 当作独立前缀整棵放行
        for shared in [
            "/",
            "/usr",
            "/usr/local",
            "/opt/homebrew",
            "/Users",
            "/home",
        ] {
            assert!(is_shared_prefix(Path::new(shared)), "{shared}");
        }
        assert!(!is_shared_prefix(&canonical_root));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
