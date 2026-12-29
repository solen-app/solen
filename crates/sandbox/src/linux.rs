//! Linux 插件子进程隔离：基于内核 Landlock LSM（Linux 5.13+）施加文件系统白名单、禁本地 TCP 端口监听与跨沙盒信号/抽象套接字隔离。
//!
//! 规则集在父进程中通过 [`landlock::Ruleset`] 构建并填充 `PathBeneath` 规则（内核返回带 `O_CLOEXEC` 的规则集描述符，
//! 不影响父进程自身）；`pre_exec` 闭包内仅复制描述符并执行无堆分配的 `restrict_self()`（`prctl(PR_SET_NO_NEW_PRIVS)`
//! 与 `landlock_restrict_self`）。

use std::path::Path;

use landlock::{
    ABI, Access, AccessFs, AccessNet, BitFlags, CompatLevel, Compatible, LandlockStatus,
    PathBeneath, PathFd, RestrictSelf, RestrictSelfError, Ruleset, RulesetAttr, RulesetCreated,
    RulesetCreatedAttr, RulesetError, Scope, make_bitflags,
};

use crate::{Backend, Error, Policy, Support, UnsupportedReason};

/// 已审阅并测试的最高 Landlock ABI 版本（`BestEffort` 下在 5.13+ 各代内核自动协商可用子集）。
const TARGET_ABI: ABI = ABI::V10;

/// 系统共享库与动态链接器目录（存在时授予只读与可执行映射权限；刻意不含 `/bin`、`/usr/bin` 等外部命令目录）。
const SYSTEM_EXEC_DIRS: &[&str] = &[
    "/lib",
    "/lib64",
    "/lib32",
    "/usr/lib",
    "/usr/lib64",
    "/usr/lib32",
];

/// 系统证书、时区与动态链接配置目录（存在时授予只读权限）。
const SYSTEM_READ_DIRS: &[&str] = &[
    "/etc/ssl",
    "/etc/pki",
    "/etc/ca-certificates",
    "/etc/alternatives",
    "/etc/ld.so.conf.d",
    "/usr/share/ca-certificates",
    "/usr/share/pki",
    "/usr/share/zoneinfo",
];

/// 系统时区与动态链接只读文件（无网络隔离时仍可读）。
const SYSTEM_READ_FILES: &[&str] = &[
    "/etc/localtime",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/dev/random",
    "/dev/urandom",
];

/// 仅允许联网插件读取的名称解析与协议表文件（`allow_network == false` 时不开放）。
const SYSTEM_NET_READ_FILES: &[&str] = &[
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/nsswitch.conf",
    "/etc/gai.conf",
    "/etc/host.conf",
    "/etc/protocols",
    "/etc/services",
];

/// 允许读写的字符设备节点。
const SYSTEM_RW_DEVICES: &[&str] = &["/dev/null", "/dev/zero"];

/// 本地名称解析运行期动态配置目录（授予 `ReadFile` 而不授予 `ReadDir`，使网络切换原子替换 `resolv.conf` 生成新 inode 后常驻进程仍可读）。
const SYSTEM_DNS_RUNTIME_DIRS: &[&str] = &[
    "/run/systemd/resolve",
    "/run/NetworkManager",
    "/run/resolvconf",
];

/// 本地名称解析守护进程套接字目录（ABI v9+ 下授予 `ResolveUnix` 连接权）。
const SYSTEM_DNS_SOCKET_DIRS: &[&str] = &["/run/systemd/resolve", "/var/run/nscd"];

pub(crate) fn detect() -> Support {
    let status = match RestrictSelf::default().no_new_privs(false).apply() {
        Ok(res) => res.landlock,
        Err(_) => return Support::Unsupported(UnsupportedReason::KernelUnsupported),
    };
    match status {
        LandlockStatus::Available {
            effective_abi,
            kernel_abi,
        } => {
            let abi = kernel_abi
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(effective_abi as u32);
            Support::Supported(Backend::LinuxLandlock { abi })
        }
        LandlockStatus::NotEnabled => Support::Unsupported(UnsupportedReason::KernelDisabled),
        LandlockStatus::NotImplemented => {
            Support::Unsupported(UnsupportedReason::KernelUnsupported)
        }
    }
}

pub(crate) fn apply(command: &mut tokio::process::Command, policy: &Policy) -> Result<(), Error> {
    let created = build_ruleset(policy)?;

    // SAFETY: `created` 规则集已在父进程中完成全部路径打开与规则装载；子进程在 `pre_exec` 中仅通过 `fcntl(F_DUPFD_CLOEXEC)`
    // 复制描述符并调用 `prctl(PR_SET_NO_NEW_PRIVS)` 与 `landlock_restrict_self`，全程无堆内存分配、无锁竞争，错误路径仅返回栈上 `errno`。
    unsafe {
        command.pre_exec(move || {
            let dup = created.try_clone()?;
            dup.restrict_self().map_err(ruleset_err_to_io)?;
            Ok(())
        });
    }
    Ok(())
}

fn build_ruleset(policy: &Policy) -> Result<RulesetCreated, Error> {
    let fs_read_only = make_bitflags!(AccessFs::{ReadFile | ReadDir});
    let fs_read_exec = make_bitflags!(AccessFs::{ReadFile | ReadDir | Execute});
    let fs_file_exec = make_bitflags!(AccessFs::{ReadFile | Execute});
    // 可写目录允许创建、修改、截断、删除与目录内重命名文件/子目录/软链接，严格禁止 `Execute`、`MakeSock`、`ResolveUnix` 等权限。
    let fs_read_write = make_bitflags!(AccessFs::{
        ReadFile
        | ReadDir
        | WriteFile
        | RemoveDir
        | RemoveFile
        | MakeDir
        | MakeReg
        | MakeSym
        | Refer
        | Truncate
    });
    let fs_rw_device = make_bitflags!(AccessFs::{ReadFile | WriteFile | Truncate});

    let net_access = if policy.allow_network {
        make_bitflags!(AccessNet::{BindTcp})
    } else {
        make_bitflags!(AccessNet::{BindTcp | ConnectTcp})
    };

    let mut created = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(TARGET_ABI))
        .and_then(|r| r.handle_access(net_access))
        .and_then(|r| r.scope(make_bitflags!(Scope::{AbstractUnixSocket | Signal})))
        .and_then(Ruleset::create)
        .map_err(|err| Error::Setup(format!("创建 Landlock 规则集失败：{err}")))?;

    for path in SYSTEM_EXEC_DIRS {
        add_optional_path(&mut created, Path::new(path), fs_read_exec)?;
    }
    for path in SYSTEM_READ_DIRS {
        add_optional_path(&mut created, Path::new(path), fs_read_only)?;
    }
    for path in SYSTEM_READ_FILES {
        add_optional_path(&mut created, Path::new(path), AccessFs::ReadFile.into())?;
    }
    for path in SYSTEM_RW_DEVICES {
        add_optional_path(&mut created, Path::new(path), fs_rw_device)?;
    }
    if policy.allow_network {
        for path in SYSTEM_NET_READ_FILES {
            add_optional_path(&mut created, Path::new(path), AccessFs::ReadFile.into())?;
        }
        for path in SYSTEM_DNS_RUNTIME_DIRS {
            add_optional_path(&mut created, Path::new(path), AccessFs::ReadFile.into())?;
        }
        for path in SYSTEM_DNS_SOCKET_DIRS {
            add_optional_path(&mut created, Path::new(path), AccessFs::ResolveUnix.into())?;
        }
    }

    for dir in &policy.read_only_dirs {
        add_required_path(&mut created, dir, fs_read_only, "打开只读沙盒目录")?;
    }
    for file in &policy.read_only_files {
        add_required_path(
            &mut created,
            file,
            AccessFs::ReadFile.into(),
            "打开只读沙盒文件",
        )?;
    }
    for dir in &policy.read_map_dirs {
        if dir.exists() {
            add_required_path(&mut created, dir, fs_read_exec, "打开依赖库目录")?;
        }
    }
    for dir in &policy.read_exec_dirs {
        add_required_path(&mut created, dir, fs_read_exec, "打开运行时目录")?;
    }
    for file in &policy.read_exec_files {
        add_required_path(&mut created, file, fs_file_exec, "打开可执行文件")?;
    }
    for dir in &policy.read_write_dirs {
        // `download` 操作若由上层传入一个尚不存在的目标目录，跳过规则装载，令子进程按常规文件不存在返回 `disk` 错误。
        if dir.exists() {
            add_required_path(&mut created, dir, fs_read_write, "打开可写沙盒目录")?;
        }
    }

    Ok(created)
}

fn add_optional_path(
    created: &mut RulesetCreated,
    path: &Path,
    access: BitFlags<AccessFs>,
) -> Result<(), Error> {
    let Ok(fd) = PathFd::new(path) else {
        return Ok(());
    };
    created
        .add_rule(PathBeneath::new(fd, access))
        .map(|_| ())
        .map_err(|err| Error::Setup(format!("添加系统路径规则 {} 失败：{err}", path.display())))
}

fn add_required_path(
    created: &mut RulesetCreated,
    path: &Path,
    access: BitFlags<AccessFs>,
    action: &'static str,
) -> Result<(), Error> {
    let fd = PathFd::new(path)
        .map_err(|err| Error::Setup(format!("{action} {} 失败：{err}", path.display())))?;
    created
        .add_rule(PathBeneath::new(fd, access))
        .map(|_| ())
        .map_err(|err| Error::Setup(format!("添加沙盒规则 {} 失败：{err}", path.display())))
}

fn ruleset_err_to_io(error: RulesetError) -> std::io::Error {
    let raw = match error {
        RulesetError::RestrictSelf(
            RestrictSelfError::SetNoNewPrivsCall { source, .. }
            | RestrictSelfError::RestrictSelfCall { source, .. },
        ) => source.raw_os_error(),
        _ => None,
    };
    std::io::Error::from_raw_os_error(raw.unwrap_or(22))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_reports_landlock_abi_and_empty_policy_builds_ruleset() {
        let sup = detect();
        if let Support::Supported(Backend::LinuxLandlock { abi }) = sup {
            assert!(abi >= 1, "Landlock ABI 版本至少为 1，实际：{abi}");
            let _created = build_ruleset(&Policy::new()).unwrap();
        }
    }
}
