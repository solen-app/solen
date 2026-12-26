//! FFmpeg 可执行文件探测与硬件加速编码器识别（Apple VideoToolbox / NVIDIA NVENC / Intel QSV / AMD AMF / VAAPI）。

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::component;
use super::{
    ComponentState, EncoderChoice, FfmpegCapabilities, FfmpegSource, HwAccelKind, TranscodeConfig,
    TranscodeEngineMode, TranscodeEnvReport, TranscodeError,
};

/// 探测子进程超时上限（秒），防止绑定挂起脚本卡死阻塞线程池。
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// 探测 stdout 最大读取字节数（2 MiB），防止高输出恶意程序 OOM。
const PROBE_MAX_STDOUT_BYTES: usize = 2 * 1024 * 1024;

#[cfg(windows)]
use std::os::windows::process::CommandExt as _;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 构造不弹控制台窗口的外部命令（Windows 自动附加 `CREATE_NO_WINDOW`）。
pub(crate) fn hidden_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// 探测单个 FFmpeg 二进制的版本与支持的 H.264 / HEVC / AAC / MP3 编码器。
pub fn probe_ffmpeg_binary(
    path: &Path,
    source: FfmpegSource,
) -> Result<FfmpegCapabilities, TranscodeError> {
    if !path.is_absolute() {
        return Err(TranscodeError::InvalidInput(format!(
            "FFmpeg 路径必须为绝对路径：{}",
            path.display()
        )));
    }
    let meta = std::fs::metadata(path).map_err(|cause| TranscodeError::Io {
        action: "检查 FFmpeg 可执行文件",
        path: path.to_path_buf(),
        cause,
    })?;
    if !meta.is_file() {
        return Err(TranscodeError::InvalidInput(format!(
            "FFmpeg 路径不是普通文件：{}",
            path.display()
        )));
    }

    let ver_stdout =
        run_bounded_probe(path, &["-hide_banner", "-version"], "执行 FFmpeg 版本探测")?;
    let version = parse_version_line(&ver_stdout).ok_or_else(|| {
        TranscodeError::EncoderFailed("无法识别目标可执行文件的 FFmpeg 版本输出".to_owned())
    })?;

    let enc_stdout = run_bounded_probe(
        path,
        &["-hide_banner", "-encoders"],
        "探测 FFmpeg 编码器清单",
    )?;
    let parsed = parse_encoders(&enc_stdout);
    Ok(FfmpegCapabilities {
        path: path.to_path_buf(),
        source,
        version,
        preferred_h264: parsed.h264.first().cloned(),
        preferred_hevc: parsed.hevc.first().cloned(),
        h264_encoders: parsed.h264,
        hevc_encoders: parsed.hevc,
        aac_encoders: parsed.aac,
        mp3_encoders: parsed.mp3,
    })
}

/// 带超时与输出上限的探测命令执行器：超时自动终止子进程并回收，防止恶意或挂起脚本卡死线程或 OOM。
fn run_bounded_probe(
    path: &Path,
    args: &[&str],
    action: &'static str,
) -> Result<String, TranscodeError> {
    let mut child = hidden_command(path)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|cause| TranscodeError::Io {
            action,
            path: path.to_path_buf(),
            cause,
        })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| TranscodeError::EncoderFailed(format!("{action}：无法读取标准输出")))?;
    let reader = std::thread::spawn(move || {
        let mut collected = Vec::new();
        let mut buf = [0u8; 8192];
        let mut reader = stdout;
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            let remain = PROBE_MAX_STDOUT_BYTES.saturating_sub(collected.len());
            if remain > 0 {
                collected.extend_from_slice(&buf[..n.min(remain)]);
            }
        }
        collected
    });

    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err(TranscodeError::EncoderFailed(format!(
                        "{action}超时（超过 {} 秒）",
                        PROBE_TIMEOUT.as_secs()
                    )));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(cause) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(TranscodeError::Io {
                    action,
                    path: path.to_path_buf(),
                    cause,
                });
            }
        }
    };
    let bytes = reader.join().unwrap_or_default();
    if !status.success() {
        return Err(TranscodeError::EncoderFailed(format!(
            "{action}返回非零退出码（{status}）"
        )));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// 在系统 `PATH` 与常见安装目录中定位本机 `ffmpeg` 可执行文件。
pub fn discover_system_ffmpeg() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe_name);
            if candidate.is_absolute() && candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    // macOS GUI 进程默认 PATH 常不含 Homebrew 目录，额外检查常见标准前缀
    #[cfg(target_os = "macos")]
    {
        for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
            let candidate = Path::new(dir).join(exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        for dir in ["/usr/bin", "/usr/local/bin"] {
            let candidate = Path::new(dir).join(exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 按当前配置与数据目录解析最终生效的 FFmpeg 能力快照。
pub fn resolve_active_ffmpeg(
    data_dir: &Path,
    config: &TranscodeConfig,
) -> Result<FfmpegCapabilities, TranscodeError> {
    match config.engine_mode {
        TranscodeEngineMode::CustomPath => {
            let Some(path) = config.custom_ffmpeg_path.as_deref() else {
                return Err(TranscodeError::ComponentMissing);
            };
            probe_ffmpeg_binary(path, FfmpegSource::CustomPath)
        }
        TranscodeEngineMode::Component => {
            let Some(state) = component::read_state(data_dir)? else {
                return Err(TranscodeError::ComponentMissing);
            };
            probe_ffmpeg_binary(
                &state.binary_path,
                FfmpegSource::OfficialComponent {
                    version: state.installed_version,
                },
            )
        }
        TranscodeEngineMode::Auto => {
            if let Ok(Some(state)) = component::read_state(data_dir)
                && let Ok(caps) = probe_ffmpeg_binary(
                    &state.binary_path,
                    FfmpegSource::OfficialComponent {
                        version: state.installed_version,
                    },
                )
            {
                return Ok(caps);
            }
            if let Some(path) = config.custom_ffmpeg_path.as_deref()
                && let Ok(caps) = probe_ffmpeg_binary(path, FfmpegSource::CustomPath)
            {
                return Ok(caps);
            }
            if let Some(sys) = discover_system_ffmpeg() {
                return probe_ffmpeg_binary(&sys, FfmpegSource::SystemPath);
            }
            Err(TranscodeError::ComponentMissing)
        }
    }
}

/// 综合探测转码环境（官方组件、自定义路径、本机 PATH 与当前生效引擎）。
pub fn probe_environment(data_dir: &Path, config: &TranscodeConfig) -> TranscodeEnvReport {
    let component_state: Option<ComponentState> = component::read_state(data_dir).ok().flatten();
    let custom_ffmpeg = config
        .custom_ffmpeg_path
        .as_deref()
        .and_then(|p| probe_ffmpeg_binary(p, FfmpegSource::CustomPath).ok());
    let system_ffmpeg = discover_system_ffmpeg()
        .and_then(|p| probe_ffmpeg_binary(&p, FfmpegSource::SystemPath).ok());
    let (active_ffmpeg, probe_error) = match resolve_active_ffmpeg(data_dir, config) {
        Ok(caps) => (Some(caps), None),
        Err(err) => (None, Some(err.to_string())),
    };
    TranscodeEnvReport {
        config: config.clone(),
        component: component_state,
        active_ffmpeg,
        system_ffmpeg,
        custom_ffmpeg,
        probe_error,
    }
}

/// 解析 `ffmpeg -version` 首行版本号（如 `ffmpeg version 8.0 Copyright ...` → `8.0`）。
pub(crate) fn parse_version_line(stdout: &str) -> Option<String> {
    let first = stdout.lines().find(|l| !l.trim().is_empty())?.trim();
    let rest = first.strip_prefix("ffmpeg version ")?;
    let version = rest.split_whitespace().next()?.trim();
    if version.is_empty() {
        None
    } else {
        Some(version.to_owned())
    }
}

pub(crate) struct ParsedEncoders {
    h264: Vec<EncoderChoice>,
    hevc: Vec<EncoderChoice>,
    aac: Vec<String>,
    mp3: Vec<String>,
}

/// 解析 `ffmpeg -encoders` 输出，并按当前平台硬件加速优先、软编兜底的顺序排列。
pub(crate) fn parse_encoders(stdout: &str) -> ParsedEncoders {
    let mut video_names = std::collections::HashSet::new();
    let mut audio_names = std::collections::HashSet::new();
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        let bytes = trimmed.as_bytes();
        // 标准编码器行以 6 位标志开头（如 `V....D libx264 ...` 或 `A....D aac ...`）
        if bytes.len() < 8 {
            continue;
        }
        let kind = bytes[0];
        if !matches!(kind, b'V' | b'A') {
            continue;
        }
        if !bytes[1..6]
            .iter()
            .all(|&b| b == b'.' || b.is_ascii_alphabetic())
            || bytes[6] != b' '
        {
            continue;
        }
        let Some(name) = trimmed[7..].split_whitespace().next() else {
            continue;
        };
        if kind == b'V' {
            video_names.insert(name.to_owned());
        } else {
            audio_names.insert(name.to_owned());
        }
    }

    let h264_order: &[(&str, HwAccelKind)] = if cfg!(target_os = "macos") {
        &[
            ("h264_videotoolbox", HwAccelKind::VideoToolbox),
            ("libx264", HwAccelKind::Software),
            ("libopenh264", HwAccelKind::Software),
        ]
    } else if cfg!(target_os = "windows") {
        &[
            ("h264_nvenc", HwAccelKind::Nvenc),
            ("h264_qsv", HwAccelKind::Qsv),
            ("h264_amf", HwAccelKind::Amf),
            ("libx264", HwAccelKind::Software),
            ("libopenh264", HwAccelKind::Software),
        ]
    } else {
        &[
            ("h264_nvenc", HwAccelKind::Nvenc),
            ("h264_qsv", HwAccelKind::Qsv),
            ("h264_vaapi", HwAccelKind::Vaapi),
            ("h264_amf", HwAccelKind::Amf),
            ("libx264", HwAccelKind::Software),
            ("libopenh264", HwAccelKind::Software),
        ]
    };

    let hevc_order: &[(&str, HwAccelKind)] = if cfg!(target_os = "macos") {
        &[
            ("hevc_videotoolbox", HwAccelKind::VideoToolbox),
            ("libx265", HwAccelKind::Software),
        ]
    } else if cfg!(target_os = "windows") {
        &[
            ("hevc_nvenc", HwAccelKind::Nvenc),
            ("hevc_qsv", HwAccelKind::Qsv),
            ("hevc_amf", HwAccelKind::Amf),
            ("libx265", HwAccelKind::Software),
        ]
    } else {
        &[
            ("hevc_nvenc", HwAccelKind::Nvenc),
            ("hevc_qsv", HwAccelKind::Qsv),
            ("hevc_vaapi", HwAccelKind::Vaapi),
            ("hevc_amf", HwAccelKind::Amf),
            ("libx265", HwAccelKind::Software),
        ]
    };

    let h264 = h264_order
        .iter()
        .filter(|(name, _)| video_names.contains(*name))
        .map(|(name, accel)| EncoderChoice {
            name: (*name).to_owned(),
            accel: *accel,
        })
        .collect();
    let hevc = hevc_order
        .iter()
        .filter(|(name, _)| video_names.contains(*name))
        .map(|(name, accel)| EncoderChoice {
            name: (*name).to_owned(),
            accel: *accel,
        })
        .collect();
    let aac = ["aac", "aac_at", "libfdk_aac"]
        .iter()
        .filter(|name| audio_names.contains(**name))
        .map(|name| (*name).to_owned())
        .collect();
    let mp3 = ["libmp3lame", "mp3"]
        .iter()
        .filter(|name| audio_names.contains(**name))
        .map(|name| (*name).to_owned())
        .collect();

    ParsedEncoders {
        h264,
        hevc,
        aac,
        mp3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_and_hardware_encoders_with_fallback_order() {
        let ver = "ffmpeg version 8.0 Copyright (c) 2000-2025 the FFmpeg developers\n";
        assert_eq!(parse_version_line(ver).as_deref(), Some("8.0"));
        assert_eq!(parse_version_line("not ffmpeg"), None);

        let sample = "\
Encoders:
 V..... = Video
 ------
 V....D libx264              libx264 H.264
 V....D h264_videotoolbox    VideoToolbox H.264
 V....D h264_nvenc           NVIDIA NVENC H.264
 V....D libx265              libx265 HEVC
 V....D hevc_videotoolbox    VideoToolbox HEVC
 V....D hevc_nvenc           NVIDIA NVENC HEVC
 A....D aac                  AAC
 A....D libmp3lame           MP3
";
        let parsed = parse_encoders(sample);
        assert!(parsed.h264.len() >= 2);
        assert!(parsed.h264[0].accel.is_hardware());
        assert_eq!(parsed.h264.last().map(|e| e.name.as_str()), Some("libx264"));
        assert!(parsed.hevc[0].accel.is_hardware());
        assert_eq!(parsed.aac, vec!["aac"]);
        assert_eq!(parsed.mp3, vec!["libmp3lame"]);
    }

    #[cfg(unix)]
    #[test]
    fn probes_mock_ffmpeg_binary_and_resolves_all_engine_modes() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        // 1. 合法 mock ffmpeg 脚本（零外部依赖，任何 Unix 环境均可实测探测全链路）
        let good = tmp.path().join("fake_ffmpeg");
        std::fs::write(
            &good,
            "#!/bin/sh\n\
             if [ \"$2\" = \"-version\" ]; then\n\
               echo \"ffmpeg version 8.0-mock Copyright (c) 2000-2025\"\n\
             else\n\
               echo \" V....D libx264 libx264\"\n\
               echo \" V....D h264_videotoolbox VT\"\n\
               echo \" V....D libx265 libx265\"\n\
               echo \" A....D aac AAC\"\n\
               echo \" A....D libmp3lame MP3\"\n\
             fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o755)).unwrap();

        let caps = probe_ffmpeg_binary(&good, FfmpegSource::CustomPath).unwrap();
        assert_eq!(caps.version, "8.0-mock");
        assert!(!caps.h264_encoders.is_empty());
        assert!(!caps.hevc_encoders.is_empty());
        assert_eq!(caps.aac_encoders, vec!["aac"]);
        assert_eq!(caps.mp3_encoders, vec!["libmp3lame"]);

        // 2. 相对路径与目录路径拒收
        assert!(
            probe_ffmpeg_binary(Path::new("relative/ffmpeg"), FfmpegSource::CustomPath).is_err()
        );
        assert!(probe_ffmpeg_binary(tmp.path(), FfmpegSource::CustomPath).is_err());

        // 3. 退出码非零的坏二进制拒收
        let bad = tmp.path().join("bad_ffmpeg");
        std::fs::write(&bad, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(probe_ffmpeg_binary(&bad, FfmpegSource::CustomPath).is_err());

        // 4. resolve_active_ffmpeg 覆盖 CustomPath / Component / Auto 与 probe_environment
        let cfg_custom = TranscodeConfig {
            engine_mode: TranscodeEngineMode::CustomPath,
            custom_ffmpeg_path: Some(good.clone()),
            ..TranscodeConfig::default()
        };
        let resolved = resolve_active_ffmpeg(&data_dir, &cfg_custom).unwrap();
        assert_eq!(resolved.path, good);
        let report = probe_environment(&data_dir, &cfg_custom);
        assert!(report.active_ffmpeg.is_some());
        assert!(report.custom_ffmpeg.is_some());

        let cfg_missing_custom = TranscodeConfig {
            engine_mode: TranscodeEngineMode::CustomPath,
            custom_ffmpeg_path: None,
            ..TranscodeConfig::default()
        };
        assert!(matches!(
            resolve_active_ffmpeg(&data_dir, &cfg_missing_custom),
            Err(TranscodeError::ComponentMissing)
        ));
        let cfg_missing_comp = TranscodeConfig {
            engine_mode: TranscodeEngineMode::Component,
            ..TranscodeConfig::default()
        };
        assert!(matches!(
            resolve_active_ffmpeg(&data_dir, &cfg_missing_comp),
            Err(TranscodeError::ComponentMissing)
        ));
        let report_missing = probe_environment(&data_dir, &cfg_missing_comp);
        assert!(report_missing.active_ffmpeg.is_none());
        assert!(report_missing.probe_error.is_some());
    }
}
