//! 定位随包内置的播放内核（`mpv`）与本机已安装的外部播放器（IINA / PotPlayer / VLC / mpv）。

use std::path::{Path, PathBuf};
use std::process::Command;

/// 定位到的内置播放内核。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinBinary {
    /// 可执行文件路径（macOS 为 `player/MacOS/mpv`，Windows 为 `player/mpv.exe`，Linux 为伴随或系统 `mpv`）
    pub executable: PathBuf,
    /// macOS MoltenVK ICD 清单路径（存在时供子进程设置 `VK_ICD_FILENAMES`）
    pub vulkan_icd: Option<PathBuf>,
}

/// 本机检测到的外部播放器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalPlayer {
    /// 展示名称（如 `IINA`、`PotPlayer`、`VLC`、`mpv`）
    pub name: &'static str,
    /// 启动方式
    pub launch: ExternalLaunch,
}

/// 外部播放器拉起方式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalLaunch {
    /// 直接调用可执行文件并传入 URL 作为最后参数
    Executable(PathBuf),
    /// macOS 通过 `/usr/bin/open -a <app_path> <url>` 打开 `.app` 包
    #[cfg(target_os = "macos")]
    MacApp(PathBuf),
}

/// 按打包态优先、开发态回退的顺序定位随包内置的 `mpv` 内核。
///
/// 不会使用 `include_bytes!` 解压到磁盘，确保 macOS `.app` 内部 Mach-O 由签名公证脚本直接覆盖。
pub fn locate_builtin() -> Result<BuiltinBinary, String> {
    let exe = std::env::current_exe().map_err(|error| {
        tr_format!(
            "无法确定 Solen 程序路径：{error}",
            "無法確定 Solen 程式路徑：{error}",
            "Could not locate the Solen executable. {error}"
        )
    })?;
    locate_builtin_from(&exe)
}

pub(crate) fn locate_builtin_from(exe: &Path) -> Result<BuiltinBinary, String> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(beside) = exe.parent() {
        #[cfg(target_os = "macos")]
        {
            roots.push(beside.join("../Resources/player"));
        }
        #[cfg(target_os = "windows")]
        {
            roots.push(beside.join("player"));
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(name) = exe.file_name() {
                roots.push(beside.join("../lib").join(name).join("player"));
            }
            roots.push(beside.join("player"));
        }
        // 开发态（target/debug/solen 或 target/release/solen）：向上查找 third_party/player/dist
        for ancestor in beside.ancestors().take(5) {
            let dev = ancestor.join("third_party/player/dist");
            if dev.is_dir() {
                roots.push(dev);
                break;
            }
        }
    }

    for root in roots {
        if let Some(found) = probe_player_root(&root) {
            return Ok(found);
        }
    }

    // Linux .deb 声明依赖系统发行版 `mpv`（匹配宿主 Wayland/X11/PipeWire/GPU 硬件解码）
    #[cfg(target_os = "linux")]
    if let Some(system_mpv) = find_in_path("mpv") {
        return Ok(BuiltinBinary {
            executable: system_mpv,
            vulkan_icd: None,
        });
    }

    Err(tr!(
        "未找到内置播放器内核，请重新安装 Solen 或在「设置 → 下载」中切换为外部播放器",
        "找不到內建播放器核心，請重新安裝 Solen 或在「設定 → 下載」中切換為外部播放器",
        "Built-in player engine not found. Reinstall Solen or switch to an external player under Settings → Download."
    )
    .to_owned())
}

fn probe_player_root(root: &Path) -> Option<BuiltinBinary> {
    #[cfg(target_os = "macos")]
    {
        let bin = root.join("MacOS/mpv");
        if bin.is_file() {
            let icd = root.join("Resources/vulkan/icd.d/MoltenVK_icd.json");
            return Some(BuiltinBinary {
                executable: bin,
                vulkan_icd: icd.is_file().then_some(icd),
            });
        }
        None
    }
    #[cfg(target_os = "windows")]
    {
        let bin = root.join("mpv.exe");
        bin.is_file().then_some(BuiltinBinary {
            executable: bin,
            vulkan_icd: None,
        })
    }
    #[cfg(target_os = "linux")]
    {
        let bin = root.join("mpv");
        if bin.is_file() {
            return Some(BuiltinBinary {
                executable: bin,
                vulkan_icd: None,
            });
        }
        let nested = root.join("bin/mpv");
        nested.is_file().then_some(BuiltinBinary {
            executable: nested,
            vulkan_icd: None,
        })
    }
}

/// 按平台检测全部已安装的外部播放器（macOS：IINA → VLC → mpv；Windows：PotPlayer → VLC → mpv；Linux：mpv → VLC）。
pub fn detect_external_players() -> Vec<ExternalPlayer> {
    let mut found = Vec::new();
    #[cfg(target_os = "macos")]
    {
        let home_apps = dirs::home_dir().map(|h| h.join("Applications"));
        for (name, bundle) in [("IINA", "IINA.app"), ("VLC", "VLC.app")] {
            let sys = PathBuf::from("/Applications").join(bundle);
            if sys.is_dir() {
                found.push(ExternalPlayer {
                    name,
                    launch: ExternalLaunch::MacApp(sys),
                });
                continue;
            }
            if let Some(user) = home_apps.as_ref().map(|d| d.join(bundle))
                && user.is_dir()
            {
                found.push(ExternalPlayer {
                    name,
                    launch: ExternalLaunch::MacApp(user),
                });
            }
        }
        if let Some(mpv) = find_in_path("mpv")
            .or_else(|| {
                let p = PathBuf::from("/opt/homebrew/bin/mpv");
                p.is_file().then_some(p)
            })
            .or_else(|| {
                let p = PathBuf::from("/usr/local/bin/mpv");
                p.is_file().then_some(p)
            })
        {
            found.push(ExternalPlayer {
                name: "mpv",
                launch: ExternalLaunch::Executable(mpv),
            });
        }
    }
    #[cfg(target_os = "windows")]
    {
        let program_files = [
            std::env::var_os("ProgramFiles").map(PathBuf::from),
            std::env::var_os("ProgramFiles(x86)").map(PathBuf::from),
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
        ];
        let potplayer_rel = [
            "DAUM/PotPlayer/PotPlayerMini64.exe",
            "DAUM/PotPlayer/PotPlayerMini.exe",
            "PotPlayer/PotPlayerMini64.exe",
            "PotPlayer/PotPlayerMini.exe",
        ];
        let mut pot_path = None;
        'pot: for base in program_files.iter().flatten() {
            for rel in potplayer_rel {
                let cand = base.join(rel);
                if cand.is_file() {
                    pot_path = Some(cand);
                    break 'pot;
                }
            }
        }
        if let Some(p) = pot_path.or_else(|| find_in_path("PotPlayerMini64.exe")) {
            found.push(ExternalPlayer {
                name: "PotPlayer",
                launch: ExternalLaunch::Executable(p),
            });
        }
        let vlc_path = program_files
            .iter()
            .flatten()
            .map(|b| b.join("VideoLAN/VLC/vlc.exe"))
            .find(|p| p.is_file())
            .or_else(|| find_in_path("vlc.exe"));
        if let Some(p) = vlc_path {
            found.push(ExternalPlayer {
                name: "VLC",
                launch: ExternalLaunch::Executable(p),
            });
        }
        if let Some(p) = find_in_path("mpv.exe") {
            found.push(ExternalPlayer {
                name: "mpv",
                launch: ExternalLaunch::Executable(p),
            });
        }
    }
    #[cfg(target_os = "linux")]
    {
        for (name, bin) in [("mpv", "mpv"), ("VLC", "vlc")] {
            if let Some(p) = find_in_path(bin) {
                found.push(ExternalPlayer {
                    name,
                    launch: ExternalLaunch::Executable(p),
                });
            }
        }
    }
    found
}

/// 按平台优先级返回首个检测到的外部播放器。
pub fn detect_external_player() -> Option<ExternalPlayer> {
    detect_external_players().into_iter().next()
}

/// 启动检测到的外部播放器打开本机流地址或本地媒体文件。
pub fn launch_external(player: &ExternalPlayer, target: &str) -> Result<(), String> {
    launch_external_with_headers(player, target, &[])
}

/// 启动检测到的外部播放器打开远端流或本地媒体文件（对支持 CLI 头注入的 `mpv` / `IINA` 传递防盗链 `Referer` / `User-Agent`）。
pub fn launch_external_with_headers(
    player: &ExternalPlayer,
    target: &str,
    headers: &[(String, String)],
) -> Result<(), String> {
    let mut cmd = match &player.launch {
        ExternalLaunch::Executable(path) => {
            let mut c = Command::new(path);
            let bin_lower = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !headers.is_empty() && (bin_lower.contains("mpv") || bin_lower.contains("iina")) {
                let is_iina = bin_lower.contains("iina");
                let mut fields = Vec::new();
                for (k, v) in headers {
                    if k.eq_ignore_ascii_case("user-agent") {
                        if is_iina {
                            c.arg(format!("--mpv-user-agent={v}"));
                        } else {
                            c.arg(format!("--user-agent={v}"));
                        }
                    } else if k.eq_ignore_ascii_case("referer") {
                        if is_iina {
                            c.arg(format!("--mpv-referrer={v}"));
                        } else {
                            c.arg(format!("--referrer={v}"));
                        }
                    } else if !v.contains(',') {
                        fields.push(format!("{k}: {v}"));
                    }
                }
                if !fields.is_empty() {
                    if is_iina {
                        c.arg(format!("--mpv-http-header-fields={}", fields.join(",")));
                    } else {
                        c.arg(format!("--http-header-fields={}", fields.join(",")));
                    }
                }
            }
            c.arg(target);
            c
        }
        #[cfg(target_os = "macos")]
        ExternalLaunch::MacApp(app_path) => {
            let mut c = Command::new("/usr/bin/open");
            c.arg("-a").arg(app_path).arg(target);
            c
        }
    };
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| {
            tr_format!(
                "无法启动外部播放器 {}：{error}",
                "無法啟動外部播放器 {}：{error}",
                "Could not launch external player {}. {error}",
                player.name
            )
        })
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locate_builtin_prefers_packaged_layout_and_finds_dev_dist() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(target_os = "macos")]
        {
            let macos_bin = dir.path().join("Solen.app/Contents/MacOS/solen");
            let mpv = dir
                .path()
                .join("Solen.app/Contents/Resources/player/MacOS/mpv");
            let icd = dir.path().join(
                "Solen.app/Contents/Resources/player/Resources/vulkan/icd.d/MoltenVK_icd.json",
            );
            std::fs::create_dir_all(macos_bin.parent().unwrap()).unwrap();
            std::fs::create_dir_all(mpv.parent().unwrap()).unwrap();
            std::fs::create_dir_all(icd.parent().unwrap()).unwrap();
            std::fs::write(&macos_bin, b"").unwrap();
            std::fs::write(&mpv, b"").unwrap();
            std::fs::write(&icd, b"{}").unwrap();
            let found = locate_builtin_from(&macos_bin).unwrap();
            assert_eq!(
                found.executable.canonicalize().unwrap(),
                mpv.canonicalize().unwrap()
            );
            assert!(found.vulkan_icd.is_some());
        }
        #[cfg(target_os = "windows")]
        {
            let exe = dir.path().join("solen.exe");
            let mpv = dir.path().join("player/mpv.exe");
            std::fs::create_dir_all(mpv.parent().unwrap()).unwrap();
            std::fs::write(&exe, b"").unwrap();
            std::fs::write(&mpv, b"").unwrap();
            let found = locate_builtin_from(&exe).unwrap();
            assert_eq!(found.executable, mpv);
        }
        #[cfg(target_os = "linux")]
        {
            let exe = dir.path().join("usr/bin/solen");
            let mpv = dir.path().join("usr/lib/solen/player/mpv");
            std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
            std::fs::create_dir_all(mpv.parent().unwrap()).unwrap();
            std::fs::write(&exe, b"").unwrap();
            std::fs::write(&mpv, b"").unwrap();
            let found = locate_builtin_from(&exe).unwrap();
            assert_eq!(
                found.executable.canonicalize().unwrap(),
                mpv.canonicalize().unwrap()
            );
        }
    }
}
