//! 注入构建提交哈希（`SOLEN_BUILD_COMMIT`），供诊断包记录版本与提交信息。
//!
//! 优先读取外部传入的 `SOLEN_BUILD_COMMIT` 环境变量；未设置时尝试调用 `git rev-parse --short=12 HEAD`；
//! 在无 `.git` 的源码归档或无 `git` 环境中回退为 `"unknown"`，不阻断构建。

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=SOLEN_BUILD_COMMIT");
    let commit = std::env::var("SOLEN_BUILD_COMMIT")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .or_else(git_short_commit)
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=SOLEN_BUILD_COMMIT={commit}");
}

fn git_short_commit() -> Option<String> {
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")?;
    let output = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .current_dir(manifest_dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty()
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'-' || b == b'g')
    {
        return None;
    }
    Some(trimmed.to_owned())
}
