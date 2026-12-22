//! 三端安全系统电源原语：仅在全部必选任务完成、通过安全门禁且 60 秒可取消倒计时归零后调用。
//!
//! 绝不使用强制断电参数（如 Windows `/f` 或 `shutdown -h now` 强杀）：一律采用操作系统优雅睡眠/关机接口，
//! 让其他应用有机会正常保存文档。

use std::process::Command;

use solen_app::AfterQueueAction;

/// 构造当前平台对应的安全电源命令 `(程序名, 参数列表)`；`AfterQueueAction::None` 返回 `None`。
pub fn power_command(action: AfterQueueAction) -> Option<(&'static str, &'static [&'static str])> {
    match action {
        AfterQueueAction::None => None,
        AfterQueueAction::Sleep => {
            #[cfg(target_os = "macos")]
            {
                Some((
                    "osascript",
                    &["-e", "tell application \"System Events\" to sleep"],
                ))
            }
            #[cfg(target_os = "windows")]
            {
                Some(("rundll32.exe", &["powrprof.dll,SetSuspendState", "0,1,0"]))
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                Some(("systemctl", &["suspend"]))
            }
        }
        AfterQueueAction::Shutdown => {
            #[cfg(target_os = "macos")]
            {
                Some((
                    "osascript",
                    &["-e", "tell application \"System Events\" to shut down"],
                ))
            }
            #[cfg(target_os = "windows")]
            {
                // 优雅关机，不传 /f 避免强杀未保存应用
                Some(("shutdown.exe", &["/s", "/t", "0"]))
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                Some(("systemctl", &["poweroff"]))
            }
        }
    }
}

/// 执行系统安全睡眠或关机；失败时如实返回错误文本，不吞掉错误。
pub fn execute(action: AfterQueueAction) -> Result<(), String> {
    let Some((program, args)) = power_command(action) else {
        return Ok(());
    };
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|error| format!("启动系统电源命令 {program} 失败：{error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!("退出码 {}", output.status)
        } else {
            stderr
        };
        return Err(format!("执行系统电源操作失败：{detail}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_commands_are_graceful_and_defined_for_current_platform() {
        assert!(power_command(AfterQueueAction::None).is_none());
        let (sleep_prog, sleep_args) = power_command(AfterQueueAction::Sleep).unwrap();
        assert!(!sleep_prog.is_empty());
        assert!(!sleep_args.is_empty());
        let (shut_prog, shut_args) = power_command(AfterQueueAction::Shutdown).unwrap();
        assert!(!shut_prog.is_empty());
        assert!(!shut_args.contains(&"/f"));
        assert!(!shut_args.contains(&"--force"));
    }
}
