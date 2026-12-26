//! 按需官方转码组件管理：minisign 签名校验 + SHA-256 核验 + 防 Zip Slip 安全解压 + 冒烟验活 + 卸载与版本回退。
//!
//! 磁盘目录布局（位于应用数据目录下）：
//! - `<data_dir>/components/ffmpeg/versions/<version>/ffmpeg(.exe)`
//! - `<data_dir>/components/ffmpeg/current.json`（记录当前版本与上一可回退版本）
//!
//! 签名可信注释格式：`solen-transcode <version> <asset_name>`，与主程序更新验签一致，
//! 防止其他版本或其他文件的合法签名被拿来冒充。

use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::probe::probe_ffmpeg_binary;
use super::{ComponentState, FfmpegSource, TranscodeError, unix_now};

const COMPONENTS_DIR: &str = "components";
const FFMPEG_COMPONENT_DIR: &str = "ffmpeg";
const VERSIONS_DIR: &str = "versions";
const STATE_FILE: &str = "current.json";
const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_EXTRACTED_BINARY_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 1024;

/// 官方转码组件远端清单条目（按目标平台架构匹配）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentManifest {
    pub version: String,
    pub assets: Vec<ComponentAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentAsset {
    /// 目标标识，如 `macos-aarch64`、`windows-x86_64`、`linux-x86_64`
    pub target: String,
    pub filename: String,
    pub url: String,
    pub signature_url: String,
    pub sha256: String,
}

/// 本地安装请求（可供在线拉取后安装或离线隔离测试直接验证完整验签与回退链路）。
#[derive(Debug, Clone)]
pub struct ComponentInstallSpec {
    pub version: String,
    pub asset_name: String,
    pub archive_path: PathBuf,
    pub signature_text: String,
    pub public_key: String,
    pub expected_sha256: String,
    pub source_url: Option<String>,
}

pub fn component_root(data_dir: &Path) -> PathBuf {
    data_dir.join(COMPONENTS_DIR).join(FFMPEG_COMPONENT_DIR)
}

pub fn current_target_triple() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "macos-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "windows-aarch64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-aarch64"
    }
}

fn validate_version_id(version: &str) -> Result<&str, TranscodeError> {
    let trimmed = version.trim();
    let first_ok = trimmed
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric());
    if !first_ok
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        || trimmed.contains("..")
    {
        return Err(TranscodeError::InvalidInput(format!(
            "非法组件版本号：{version}"
        )));
    }
    Ok(trimmed)
}

fn random_hex_suffix() -> Result<String, TranscodeError> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes)
        .map_err(|e| TranscodeError::Component(format!("生成临时随机标识失败：{e}")))?;
    Ok(hex_lower(&bytes))
}

fn binary_name() -> &'static str {
    if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    }
}

/// 读取当前已安装的官方转码组件状态；未安装或状态文件指向目录外路径时返回 `Ok(None)`。
pub fn read_state(data_dir: &Path) -> Result<Option<ComponentState>, TranscodeError> {
    let root = component_root(data_dir);
    let path = root.join(STATE_FILE);
    match fs::read_to_string(&path) {
        Ok(text) => {
            let state: ComponentState = serde_json::from_str(&text)
                .map_err(|e| TranscodeError::Component(format!("组件状态文件损坏：{e}")))?;
            let version = match validate_version_id(&state.installed_version) {
                Ok(v) => v,
                Err(_) => return Ok(None),
            };
            let expected_bin = root.join(VERSIONS_DIR).join(version).join(binary_name());
            if state.binary_path != expected_bin {
                return Ok(None);
            }
            let meta = match fs::symlink_metadata(&expected_bin) {
                Ok(m) => m,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(cause) => {
                    return Err(TranscodeError::Io {
                        action: "检查转码组件二进制",
                        path: expected_bin,
                        cause,
                    });
                }
            };
            if !meta.is_file() {
                return Ok(None);
            }
            Ok(Some(state))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(cause) => Err(TranscodeError::Io {
            action: "读取转码组件状态",
            path,
            cause,
        }),
    }
}

/// 校验 `.minisig` 签名（可信注释须精确等于 `solen-transcode <version> <asset_name>`）与 SHA-256，
/// 在同一文件句柄上流式验签并安全解压出 `ffmpeg(.exe)`（消除 TOCTOU），冒烟验活后原子切换 `current.json`（保留旧版以支持一键回退）。
pub fn install_verified_archive(
    data_dir: &Path,
    spec: &ComponentInstallSpec,
) -> Result<ComponentState, TranscodeError> {
    let version = validate_version_id(&spec.version)?;
    let asset_name = spec.asset_name.trim();
    if asset_name.is_empty() || asset_name.contains(['/', '\\']) {
        return Err(TranscodeError::InvalidInput(format!(
            "非法组件包文件名：{}",
            spec.asset_name
        )));
    }
    let mut archive_file = File::open(&spec.archive_path).map_err(|cause| TranscodeError::Io {
        action: "打开组件安装包",
        path: spec.archive_path.clone(),
        cause,
    })?;
    let archive_meta = archive_file
        .metadata()
        .map_err(|cause| TranscodeError::Io {
            action: "读取组件安装包元信息",
            path: spec.archive_path.clone(),
            cause,
        })?;
    if !archive_meta.is_file() || archive_meta.len() > MAX_ARCHIVE_BYTES {
        return Err(TranscodeError::ComponentVerify(
            "组件安装包不是常规文件或超出允许大小上限".to_owned(),
        ));
    }

    // 1. 在同一句柄上流式校验 minisign 签名、可信注释与压缩包 SHA-256（杜绝验签后替换文件 TOCTOU）
    let key = parse_public_key(&spec.public_key)?;
    let signature = minisign_verify::Signature::decode(&spec.signature_text)
        .map_err(|e| TranscodeError::ComponentVerify(format!("组件签名解析失败：{e}")))?;
    let expected_comment = format!("solen-transcode {version} {asset_name}");
    if signature.trusted_comment() != expected_comment {
        return Err(TranscodeError::ComponentVerify(format!(
            "组件签名注释不匹配（期望「{expected_comment}」，实际「{}」）",
            signature.trusted_comment()
        )));
    }
    let archive_sha =
        verify_file_and_sha256(&mut archive_file, &spec.archive_path, &key, &signature)?;
    let expected_sha = spec.expected_sha256.trim().to_ascii_lowercase();
    if !expected_sha.is_empty() && archive_sha != expected_sha {
        return Err(TranscodeError::ComponentVerify(format!(
            "组件 SHA-256 不匹配（期望 {expected_sha}，实际 {archive_sha}）"
        )));
    }
    archive_file
        .seek(SeekFrom::Start(0))
        .map_err(|cause| TranscodeError::Io {
            action: "重置组件压缩包读取位置",
            path: spec.archive_path.clone(),
            cause,
        })?;

    // 2. 使用随机暂存目录安全解压，防止并发碰撞或半截目录污染正式版本目录
    let root = component_root(data_dir);
    let versions_dir = root.join(VERSIONS_DIR);
    fs::create_dir_all(&versions_dir).map_err(|cause| TranscodeError::Io {
        action: "创建组件版本目录",
        path: versions_dir.clone(),
        cause,
    })?;
    let stage_dir = versions_dir.join(format!(".stage-{version}-{}", random_hex_suffix()?));
    fs::create_dir_all(&stage_dir).map_err(|cause| TranscodeError::Io {
        action: "创建组件暂存目录",
        path: stage_dir.clone(),
        cause,
    })?;

    let final_dir = versions_dir.join(version);
    let mut moved_to_final = false;
    let install_result = (|| -> Result<ComponentState, TranscodeError> {
        let extracted_bin = extract_ffmpeg_from_zip_file(archive_file, &stage_dir)?;
        // 3. 冒烟验证解压出的 FFmpeg 二进制真实可执行且返回版本号，并统一记录二进制 SHA-256
        let _caps = probe_ffmpeg_binary(
            &extracted_bin,
            FfmpegSource::OfficialComponent {
                version: version.to_owned(),
            },
        )?;
        let bin_sha = sha256_file(&extracted_bin)?;

        let previous = read_state(data_dir)?
            .map(|s| s.installed_version)
            .filter(|prev| prev != version);

        if final_dir.exists() {
            fs::remove_dir_all(&final_dir).map_err(|cause| TranscodeError::Io {
                action: "替换同版本组件目录",
                path: final_dir.clone(),
                cause,
            })?;
        }
        fs::rename(&stage_dir, &final_dir).map_err(|cause| TranscodeError::Io {
            action: "提交组件版本目录",
            path: final_dir.clone(),
            cause,
        })?;
        moved_to_final = true;
        let final_bin = final_dir.join(binary_name());

        let state = ComponentState {
            installed_version: version.to_owned(),
            previous_version: previous,
            binary_path: final_bin,
            sha256: bin_sha,
            installed_at: unix_now(),
            source_url: spec.source_url.clone(),
        };
        write_state_atomic(&root, &state)?;
        Ok(state)
    })();

    if install_result.is_err() {
        let _ = fs::remove_dir_all(&stage_dir);
        if moved_to_final {
            let _ = fs::remove_dir_all(&final_dir);
        }
    }
    install_result
}

/// 回退至上一个已安装的官方转码组件版本并冒烟验活。
pub fn rollback_component(data_dir: &Path) -> Result<ComponentState, TranscodeError> {
    let Some(current) = read_state(data_dir)? else {
        return Err(TranscodeError::Component("尚未安装官方转码组件".to_owned()));
    };
    let Some(prev_version) = current.previous_version.as_deref() else {
        return Err(TranscodeError::Component(
            "没有可回退的旧版转码组件".to_owned(),
        ));
    };
    let prev_version = validate_version_id(prev_version)?;
    let root = component_root(data_dir);
    let prev_bin = root
        .join(VERSIONS_DIR)
        .join(prev_version)
        .join(binary_name());
    if !prev_bin.is_file() {
        return Err(TranscodeError::Component(format!(
            "旧版组件二进制已缺失：{}",
            prev_bin.display()
        )));
    }
    let _caps = probe_ffmpeg_binary(
        &prev_bin,
        FfmpegSource::OfficialComponent {
            version: prev_version.to_owned(),
        },
    )?;
    let sha256 = sha256_file(&prev_bin)?;
    let rolled = ComponentState {
        installed_version: prev_version.to_owned(),
        previous_version: Some(current.installed_version),
        binary_path: prev_bin,
        sha256,
        installed_at: unix_now(),
        source_url: current.source_url,
    };
    write_state_atomic(&root, &rolled)?;
    Ok(rolled)
}

/// 完整卸载已安装的官方转码组件（不影响用户自定义本机 FFmpeg 路径）。
pub fn uninstall_component(data_dir: &Path) -> Result<(), TranscodeError> {
    let root = component_root(data_dir);
    if !root.exists() {
        return Ok(());
    }
    fs::remove_dir_all(&root).map_err(|cause| TranscodeError::Io {
        action: "卸载官方转码组件",
        path: root,
        cause,
    })
}

fn parse_public_key(raw: &str) -> Result<minisign_verify::PublicKey, TranscodeError> {
    let trimmed = raw.trim();
    if trimmed.contains('\n') {
        minisign_verify::PublicKey::decode(trimmed)
    } else {
        minisign_verify::PublicKey::from_base64(trimmed)
    }
    .map_err(|e| TranscodeError::ComponentVerify(format!("组件验签公钥无效：{e}")))
}

fn verify_file_and_sha256(
    file: &mut File,
    path: &Path,
    key: &minisign_verify::PublicKey,
    signature: &minisign_verify::Signature,
) -> Result<String, TranscodeError> {
    let mut verifier = key
        .verify_stream(signature)
        .map_err(|e| TranscodeError::ComponentVerify(format!("初始化签名校验器失败：{e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|cause| TranscodeError::Io {
            action: "读取组件压缩包",
            path: path.to_path_buf(),
            cause,
        })?;
        if n == 0 {
            break;
        }
        verifier.update(&buf[..n]);
        hasher.update(&buf[..n]);
    }
    verifier
        .finalize()
        .map_err(|e| TranscodeError::ComponentVerify(format!("组件 minisign 签名校验失败：{e}")))?;
    Ok(hex_lower(&hasher.finalize()))
}

fn extract_ffmpeg_from_zip_file(file: File, dest_dir: &Path) -> Result<PathBuf, TranscodeError> {
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| TranscodeError::ComponentVerify(format!("组件压缩包格式无效：{e}")))?;
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(TranscodeError::ComponentVerify(format!(
            "组件压缩包条目过多（{} > {MAX_ZIP_ENTRIES}）",
            archive.len()
        )));
    }
    let wanted_name = binary_name();
    let mut target_index: Option<usize> = None;

    // 先全量扫描全部条目，杜绝符号链接、路径穿越与超限条目藏在目标文件之后
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| TranscodeError::ComponentVerify(format!("读取压缩包条目失败：{e}")))?;
        let raw_name = entry
            .name()
            .map_err(|e| TranscodeError::ComponentVerify(format!("读取压缩包条目名失败：{e}")))?
            .into_owned();
        if entry.is_symlink() {
            return Err(TranscodeError::ComponentVerify(format!(
                "组件压缩包包含禁止的符号链接：{raw_name}"
            )));
        }
        let rel = Path::new(&raw_name);
        for comp in rel.components() {
            if matches!(
                comp,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            ) {
                return Err(TranscodeError::ComponentVerify(format!(
                    "组件压缩包包含非法穿越路径：{raw_name}"
                )));
            }
        }
        if entry.is_dir() {
            continue;
        }
        if let Some(file_name) = rel.file_name().and_then(|n| n.to_str())
            && file_name.eq_ignore_ascii_case(wanted_name)
        {
            if entry.size() > MAX_EXTRACTED_BINARY_BYTES {
                return Err(TranscodeError::ComponentVerify(
                    "解压出的 FFmpeg 二进制超出大小上限".to_owned(),
                ));
            }
            if target_index.is_none() {
                target_index = Some(i);
            }
        }
    }

    let Some(idx) = target_index else {
        return Err(TranscodeError::ComponentVerify(format!(
            "组件压缩包内未找到 {wanted_name}"
        )));
    };

    let mut entry = archive
        .by_index(idx)
        .map_err(|e| TranscodeError::ComponentVerify(format!("读取目标条目失败：{e}")))?;
    let target = dest_dir.join(wanted_name);
    let mut out = File::create(&target).map_err(|cause| TranscodeError::Io {
        action: "写出 FFmpeg 二进制",
        path: target.clone(),
        cause,
    })?;
    let mut limited = entry.by_ref().take(MAX_EXTRACTED_BINARY_BYTES + 1);
    let written = io::copy(&mut limited, &mut out).map_err(|cause| TranscodeError::Io {
        action: "解压 FFmpeg 二进制",
        path: target.clone(),
        cause,
    })?;
    if written > MAX_EXTRACTED_BINARY_BYTES {
        return Err(TranscodeError::ComponentVerify(
            "解压出的 FFmpeg 二进制超出大小上限".to_owned(),
        ));
    }
    out.sync_all().map_err(|cause| TranscodeError::Io {
        action: "同步 FFmpeg 二进制",
        path: target.clone(),
        cause,
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).map_err(|cause| {
            TranscodeError::Io {
                action: "设置可执行权限",
                path: target.clone(),
                cause,
            }
        })?;
    }
    Ok(target)
}

fn write_state_atomic(root: &Path, state: &ComponentState) -> Result<(), TranscodeError> {
    let target = root.join(STATE_FILE);
    let temp = root.join(format!(".{STATE_FILE}.{}.part", random_hex_suffix()?));
    let json = serde_json::to_vec_pretty(state)
        .map_err(|e| TranscodeError::Component(format!("序列化组件状态失败：{e}")))?;
    let mut file = File::create(&temp).map_err(|cause| TranscodeError::Io {
        action: "写入组件状态临时文件",
        path: temp.clone(),
        cause,
    })?;
    let write_res = (|| -> io::Result<()> {
        file.write_all(&json)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(cause) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(TranscodeError::Io {
            action: "写入组件状态临时文件",
            path: temp,
            cause,
        });
    }
    if let Err(cause) = fs::rename(&temp, &target) {
        let _ = fs::remove_file(&temp);
        return Err(TranscodeError::Io {
            action: "更新组件状态文件",
            path: target,
            cause,
        });
    }
    Ok(())
}

pub(crate) fn sha256_file(path: &Path) -> Result<String, TranscodeError> {
    let mut file = File::open(path).map_err(|cause| TranscodeError::Io {
        action: "读取文件计算校验值",
        path: path.to_path_buf(),
        cause,
    })?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|cause| TranscodeError::Io {
            action: "读取文件计算校验值",
            path: path.to_path_buf(),
            cause,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PUB: &str = include_str!("../../tests/fixtures/update/test.pub");
    const TEST_SIG: &str =
        include_str!("../../tests/fixtures/update/Solen_99.0.0_aarch64.dmg.minisig");

    #[test]
    fn rejects_invalid_version_and_zip_slip_entries() {
        assert!(validate_version_id("../evil").is_err());
        assert!(validate_version_id(".").is_err());
        assert!(validate_version_id(".hidden").is_err());
        assert!(validate_version_id("").is_err());
        assert!(validate_version_id("8.0.1-solen1").is_ok());
        assert!(!current_target_triple().is_empty());

        let tmp = tempfile::tempdir().unwrap();
        let bad_zip = tmp.path().join("bad.zip");
        {
            let f = File::create(&bad_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("../ffmpeg", opts).unwrap();
            zw.write_all(b"evil").unwrap();
            zw.finish().unwrap();
        }
        let err =
            extract_ffmpeg_from_zip_file(File::open(&bad_zip).unwrap(), tmp.path()).unwrap_err();
        assert!(matches!(err, TranscodeError::ComponentVerify(_)), "{err:?}");

        // 缺少目标二进制文件的压缩包也被拒绝
        let empty_zip = tmp.path().join("empty.zip");
        {
            let f = File::create(&empty_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("README.txt", opts).unwrap();
            zw.write_all(b"hi").unwrap();
            zw.finish().unwrap();
        }
        let err =
            extract_ffmpeg_from_zip_file(File::open(&empty_zip).unwrap(), tmp.path()).unwrap_err();
        assert!(matches!(err, TranscodeError::ComponentVerify(_)), "{err:?}");
    }

    #[test]
    fn install_rejects_bad_comment_bad_signature_and_supports_rollback_uninstall() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        assert!(read_state(&data_dir).unwrap().is_none());
        assert!(rollback_component(&data_dir).is_err());
        uninstall_component(&data_dir).unwrap();

        let dummy_zip = tmp.path().join("ffmpeg.zip");
        std::fs::write(&dummy_zip, b"not-a-valid-signed-archive").unwrap();

        // 可信注释不匹配（非 solen-transcode 前缀）必须被拒收
        let wrong_comment = ComponentInstallSpec {
            version: "8.0.0".to_owned(),
            asset_name: "ffmpeg.zip".to_owned(),
            archive_path: dummy_zip.clone(),
            signature_text: TEST_SIG.to_owned(),
            public_key: TEST_PUB.to_owned(),
            expected_sha256: String::new(),
            source_url: None,
        };
        assert!(matches!(
            install_verified_archive(&data_dir, &wrong_comment),
            Err(TranscodeError::ComponentVerify(_))
        ));

        // 非法路径与非法公钥拒收
        let mut bad_asset = wrong_comment.clone();
        bad_asset.asset_name = "../ffmpeg.zip".to_owned();
        assert!(matches!(
            install_verified_archive(&data_dir, &bad_asset),
            Err(TranscodeError::InvalidInput(_))
        ));
        let mut bad_key = wrong_comment;
        bad_key.public_key = "not-base64-key".to_owned();
        assert!(matches!(
            install_verified_archive(&data_dir, &bad_key),
            Err(TranscodeError::ComponentVerify(_))
        ));

        // 无需宿主系统 ffmpeg：用打包进 zip 的 mock 可执行脚本完整验证提取、状态读写、版本回退与卸载
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mock_script = b"#!/bin/sh\ncase \"$*\" in\n  *-version*) echo 'ffmpeg version 8.0-mock Copyright (c) 2000-2025 the FFmpeg developers'; exit 0 ;;\n  *) echo ' V..... libx264 H.264'; echo ' A..... aac AAC'; exit 0 ;;\nesac\n";
            let root = component_root(&data_dir);
            let v1_dir = root.join(VERSIONS_DIR).join("8.0.0");
            let v2_dir = root.join(VERSIONS_DIR).join("8.0.1");
            std::fs::create_dir_all(&v1_dir).unwrap();
            std::fs::create_dir_all(&v2_dir).unwrap();
            let v1_bin = v1_dir.join(binary_name());
            let v2_bin = v2_dir.join(binary_name());
            for bin in [&v1_bin, &v2_bin] {
                std::fs::write(bin, mock_script).unwrap();
                std::fs::set_permissions(bin, fs::Permissions::from_mode(0o755)).unwrap();
            }

            // 打包并验证合法 zip 提取 + 权限设置
            let good_zip = tmp.path().join("good.zip");
            {
                let f = File::create(&good_zip).unwrap();
                let mut zw = zip::ZipWriter::new(f);
                let opts = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored);
                zw.start_file(format!("bin/{}", binary_name()), opts)
                    .unwrap();
                zw.write_all(mock_script).unwrap();
                zw.finish().unwrap();
            }
            let extract_dir = tmp.path().join("extracted");
            std::fs::create_dir_all(&extract_dir).unwrap();
            let extracted =
                extract_ffmpeg_from_zip_file(File::open(&good_zip).unwrap(), &extract_dir).unwrap();
            assert!(extracted.is_file());

            // 写入 v2 状态（前版本 v1）并执行回退 -> v1，再卸载清空
            let state_v2 = ComponentState {
                installed_version: "8.0.1".to_owned(),
                previous_version: Some("8.0.0".to_owned()),
                binary_path: v2_bin,
                sha256: sha256_file(&v1_bin).unwrap(),
                installed_at: unix_now(),
                source_url: Some("https://solenapp.org/components/ffmpeg".to_owned()),
            };
            write_state_atomic(&root, &state_v2).unwrap();
            assert_eq!(
                read_state(&data_dir).unwrap().unwrap().installed_version,
                "8.0.1"
            );

            let rolled = rollback_component(&data_dir).unwrap();
            assert_eq!(rolled.installed_version, "8.0.0");
            assert_eq!(rolled.previous_version.as_deref(), Some("8.0.1"));
            assert!(rolled.binary_path.is_file());

            uninstall_component(&data_dir).unwrap();
            assert!(read_state(&data_dir).unwrap().is_none());
        }

        // 校验 read_state 防逃逸：指向受管目录之外的 binary_path 或非法版本号必须返回 None
        let root = component_root(&data_dir);
        std::fs::create_dir_all(&root).unwrap();
        let escaped = ComponentState {
            installed_version: "8.0.1".to_owned(),
            previous_version: None,
            binary_path: tmp.path().join("outside_ffmpeg"),
            sha256: "00".repeat(32),
            installed_at: unix_now(),
            source_url: None,
        };
        write_state_atomic(&root, &escaped).unwrap();
        assert!(read_state(&data_dir).unwrap().is_none());

        let bad_ver = ComponentState {
            installed_version: "../evil".to_owned(),
            ..escaped
        };
        write_state_atomic(&root, &bad_ver).unwrap();
        assert!(read_state(&data_dir).unwrap().is_none());

        // 损坏的 current.json 必须返回显式错误而非静默降级
        std::fs::write(root.join(STATE_FILE), "{bad json").unwrap();
        assert!(matches!(
            read_state(&data_dir),
            Err(TranscodeError::Component(_))
        ));

        // 压缩包包含符号链接条目必须被拒收，且不依赖宿主 ffmpeg 验证回退路径
        #[cfg(unix)]
        {
            let sym_zip = tmp.path().join("sym.zip");
            {
                let f = File::create(&sym_zip).unwrap();
                let mut zw = zip::ZipWriter::new(f);
                zw.add_symlink(
                    "ffmpeg",
                    "/bin/sh",
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
                zw.finish().unwrap();
            }
            let err = extract_ffmpeg_from_zip_file(File::open(&sym_zip).unwrap(), tmp.path())
                .unwrap_err();
            assert!(matches!(err, TranscodeError::ComponentVerify(_)), "{err:?}");

            let mock_data = tmp.path().join("mock_data");
            let mock_root = component_root(&mock_data);
            let v1_dir = mock_root.join(VERSIONS_DIR).join("1.0.0");
            let v2_dir = mock_root.join(VERSIONS_DIR).join("1.1.0");
            std::fs::create_dir_all(&v1_dir).unwrap();
            std::fs::create_dir_all(&v2_dir).unwrap();
            let v1_bin = v1_dir.join(binary_name());
            let v2_bin = v2_dir.join(binary_name());
            let script = "#!/bin/sh\ncase \"$*\" in\n  *-version*) echo 'ffmpeg version 7.1-mock Copyright (c) 2000-2025 the FFmpeg developers'; exit 0 ;;\n  *) echo ' V..... libx264 H.264'; echo ' A..... aac AAC'; exit 0 ;;\nesac\n";
            use std::os::unix::fs::PermissionsExt as _;
            for bin in [&v1_bin, &v2_bin] {
                std::fs::write(bin, script).unwrap();
                std::fs::set_permissions(bin, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let st_no_prev = ComponentState {
                installed_version: "1.1.0".to_owned(),
                previous_version: None,
                binary_path: v2_bin.clone(),
                sha256: sha256_file(&v2_bin).unwrap(),
                installed_at: unix_now(),
                source_url: None,
            };
            write_state_atomic(&mock_root, &st_no_prev).unwrap();
            assert!(rollback_component(&mock_data).is_err());

            let st_with_prev = ComponentState {
                previous_version: Some("1.0.0".to_owned()),
                ..st_no_prev
            };
            write_state_atomic(&mock_root, &st_with_prev).unwrap();
            let rolled = rollback_component(&mock_data).unwrap();
            assert_eq!(rolled.installed_version, "1.0.0");
            assert_eq!(rolled.previous_version.as_deref(), Some("1.1.0"));

            std::fs::remove_file(&v2_bin).unwrap();
            assert!(rollback_component(&mock_data).is_err());
        }
    }
}
