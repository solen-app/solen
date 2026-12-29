//! Windows 插件子进程隔离与进程树生命周期管理：
//! 1. **Job Object 进程树原子回收**：所有子进程（无论是否启用沙盒隔离）均以 `CREATE_SUSPENDED` 启动，
//!    先通过 `AssignProcessToJobObject` 绑定至带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`（且不开启 breakaway）的独立匿名
//!    Job Object，再调用 `ResumeThread`，确保强杀或宿主异常崩溃时由 Windows 内核原子终止整棵子孙进程树并即时释放文件锁。
//! 2. **显式句柄继承白名单**：通过 `STARTUPINFOEXW` 的 `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 严格限定仅继承标准输入/输出/错误管道，
//!    防止宿主进程的 SQLite、套接字或其他句柄泄漏至插件子进程。
//! 3. **受限主令牌 + 按路径确定性隔离 SID 双重 DACL 校验 + 低完整性级别（Low IL）**：
//!    对未声明 `browser-cookies` 的插件子进程，移除除 `SeChangeNotifyPrivilege` 外的全部特权、禁用管理员与高权组，
//!    在 `RestrictedSids` 中仅列入最小系统运行组与当前策略显式授权路径派生的 128-bit 隔离 SID（不含当前用户 `User SID`），
//!    将完整性级别降为 `Low Mandatory Level`（`S-1-16-4096`），配合目录受保护 DACL 实现按槽读写隔离与默认新建文件无执行位继承。

use std::collections::HashSet;
use std::ffi::{OsStr, c_void};
use std::fmt;
use std::future::Future;
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
use std::os::windows::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::ExitStatus;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::sync::oneshot;

use crate::process::{SpawnError, SpawnSpec, StdioMode};
use crate::win_util::{
    build_env_block_utf16, derive_sandbox_subauthorities, encode_command_line_utf16,
    expand_file_generic_mask,
};
use crate::{Backend, Error, Policy, Support, UnsupportedReason};

type RawWinHandle = *mut c_void;
type Psid = *mut c_void;
type Pacl = *mut c_void;
type PSecurityDescriptor = *mut c_void;
type WinBool = i32;
type Dword = u32;
type Word = u16;
type MachineSidPrefix = (u32, u32, u32);

const INVALID_HANDLE_VALUE: RawWinHandle = -1isize as RawWinHandle;

const FILE_FLAG_BACKUP_SEMANTICS: Dword = 0x0200_0000;
const FILE_PERSISTENT_ACLS: Dword = 0x0000_0008;
const FILE_SHARE_READ: Dword = 0x0000_0001;
const FILE_SHARE_WRITE: Dword = 0x0000_0002;
const OPEN_EXISTING: Dword = 3;
const FILE_ATTRIBUTE_NORMAL: Dword = 0x0000_0080;
const FILE_ATTRIBUTE_REPARSE_POINT: Dword = 0x0000_0400;

const GENERIC_ALL: Dword = 0x1000_0000;
const GENERIC_EXECUTE: Dword = 0x2000_0000;
const GENERIC_WRITE: Dword = 0x4000_0000;
const GENERIC_READ: Dword = 0x8000_0000;

const FILE_EXECUTE: Dword = 0x0000_0020;
const FILE_TRAVERSE: Dword = 0x0000_0020;
const FILE_ALL_ACCESS: Dword = 0x001F_01FF;
const FILE_GENERIC_READ: Dword = 0x0012_0089;
const FILE_GENERIC_WRITE: Dword = 0x0012_0116;
const FILE_GENERIC_EXECUTE: Dword = 0x0012_00A0;
const DELETE_RIGHT: Dword = 0x0001_0000;
/// 可写目录及文件授予的完整读写与删除权限（严格不含 `0x20 FILE_EXECUTE`）。
const RW_NO_EXEC_MASK: Dword = FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE_RIGHT;
const RO_SPECIFIC_MASK: Dword = FILE_GENERIC_READ;
const RX_SPECIFIC_MASK: Dword = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;

const OBJECT_INHERIT_ACE: u8 = 0x01;
const CONTAINER_INHERIT_ACE: u8 = 0x02;
const NO_PROPAGATE_INHERIT_ACE: u8 = 0x04;
const INHERIT_ONLY_ACE: u8 = 0x08;
const INHERIT_OI_CI: Dword = 0x0000_0003;
const INHERIT_CI_ONLY: Dword = 0x0000_0002;
const INHERIT_NONE: Dword = 0x0000_0000;
const ACL_REVISION: Dword = 2;
const VOLUME_NAME_DOS: Dword = 0x0000_0000;
const DRIVE_REMOTE: u32 = 4;

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
const SYSTEM_MANDATORY_LABEL_ACE_TYPE: u8 = 0x11;

const SE_DACL_PROTECTED: Word = 0x1000;
const SE_FILE_OBJECT: u32 = 1;
const DACL_SECURITY_INFORMATION: Dword = 0x0000_0004;
const LABEL_SECURITY_INFORMATION: Dword = 0x0000_0010;
const UNPROTECTED_DACL_SECURITY_INFORMATION: Dword = 0x2000_0000;
const PROTECTED_DACL_SECURITY_INFORMATION: Dword = 0x8000_0000;
const SET_ACCESS: u32 = 2;
const TRUSTEE_IS_SID: u32 = 0;

const TOKEN_ASSIGN_PRIMARY: Dword = 0x0001;
const TOKEN_DUPLICATE: Dword = 0x0002;
const TOKEN_QUERY: Dword = 0x0008;
const TOKEN_ADJUST_DEFAULT: Dword = 0x0080;
const TOKEN_OPEN_MASK: Dword =
    TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT;

const TOKEN_USER_CLASS: u32 = 1;
const TOKEN_GROUPS_CLASS: u32 = 2;
const TOKEN_PRIVILEGES_CLASS: u32 = 3;
const TOKEN_DEFAULT_DACL_CLASS: u32 = 6;
const TOKEN_INTEGRITY_LEVEL_CLASS: u32 = 25;

const LUA_TOKEN: Dword = 0x0000_0004;
const SE_GROUP_INTEGRITY: Dword = 0x0000_0020;
const SE_GROUP_LOGON_ID: Dword = 0xC000_0000;

const HANDLE_FLAG_INHERIT: Dword = 0x0000_0001;
const STARTF_USESTDHANDLES: Dword = 0x0000_0100;
const CREATE_SUSPENDED: Dword = 0x0000_0004;
const CREATE_UNICODE_ENVIRONMENT: Dword = 0x0000_0400;
const EXTENDED_STARTUPINFO_PRESENT: Dword = 0x0008_0000;
const CREATE_NO_WINDOW: Dword = 0x0800_0000;
const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;

const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: Dword = 0x0000_0008;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: Dword = 0x0000_2000;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;

const WAIT_OBJECT_0: Dword = 0x0000_0000;
const INFINITE: Dword = 0xFFFF_FFFF;
const WT_EXECUTEINWAITTHREAD: Dword = 0x0000_0004;
const WT_EXECUTEONLYONCE: Dword = 0x0000_0008;

/// 串行化慢路径 NTFS 目录树 ACL 更新，避免多个并发首次启动的插件进程同时改写共享运行时目录 DACL。
static ACL_MUTATION_LOCK: Mutex<()> = Mutex::new(());
/// 串行化「置子进程端标准流句柄可继承 -> `CreateProcess*` -> 关闭子进程端副本」的微秒级窗口，杜绝跨线程句柄误继承。
static SPAWN_INHERIT_LOCK: Mutex<()> = Mutex::new(());
/// 为每次派生的受限主令牌分配进程内单调唯一实例号，使不同沙盒进程间的匿名管道与内核对象默认 DACL 彼此隔离。
static INSTANCE_SID_SEQ: AtomicU64 = AtomicU64::new(1);
type VerifiedTreeCache = Mutex<HashSet<(PathBuf, [u32; 4])>>;
/// 缓存进程内已完成整棵子树核验的不可变运行时只读执行目录 `(canonical_dir, derived_sid_subs)`，避免重复 `spawn` 阻塞工作线程扫描数千标准库文件。
static VERIFIED_EXEC_TREES: OnceLock<VerifiedTreeCache> = OnceLock::new();

#[repr(C)]
#[derive(Clone, Copy)]
struct SecurityAttributes {
    length: Dword,
    security_descriptor: PSecurityDescriptor,
    inherit_handle: WinBool,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SidIdentifierAuthority {
    value: [u8; 6],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Luid {
    low_part: Dword,
    high_part: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct LuidAndAttributes {
    luid: Luid,
    attributes: Dword,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SidAndAttributes {
    sid: Psid,
    attributes: Dword,
}

#[repr(C)]
struct TokenMandatoryLabel {
    label: SidAndAttributes,
}

#[repr(C)]
struct TokenDefaultDacl {
    default_dacl: Pacl,
}

#[repr(C)]
struct TrusteeW {
    multiple_trustee: *mut TrusteeW,
    multiple_trustee_operation: u32,
    trustee_form: u32,
    trustee_type: u32,
    ptstr_name: *mut u16,
}

#[repr(C)]
struct ExplicitAccessW {
    grf_access_permissions: Dword,
    grf_access_mode: u32,
    grf_inheritance: Dword,
    trustee: TrusteeW,
}

#[repr(C)]
#[derive(Default)]
struct AclSizeInformation {
    ace_count: Dword,
    acl_bytes_in_use: Dword,
    acl_bytes_free: Dword,
}

#[repr(C)]
struct AceHeader {
    ace_type: u8,
    ace_flags: u8,
    ace_size: Word,
}

#[repr(C)]
struct AccessAllowedAceHeader {
    header: AceHeader,
    mask: Dword,
    sid_start: Dword,
}

#[repr(C)]
struct StartupInfoW {
    cb: Dword,
    reserved: *mut u16,
    desktop: *mut u16,
    title: *mut u16,
    x: Dword,
    y: Dword,
    x_size: Dword,
    y_size: Dword,
    x_count_chars: Dword,
    y_count_chars: Dword,
    fill_attribute: Dword,
    flags: Dword,
    show_window: Word,
    cb_reserved2: Word,
    lp_reserved2: *mut u8,
    std_input: RawWinHandle,
    std_output: RawWinHandle,
    std_error: RawWinHandle,
}

#[repr(C)]
struct StartupInfoExW {
    startup_info: StartupInfoW,
    attribute_list: *mut c_void,
}

#[repr(C)]
struct ProcessInformation {
    process: RawWinHandle,
    thread: RawWinHandle,
    process_id: Dword,
    thread_id: Dword,
}

#[repr(C)]
#[derive(Default)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: Dword,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: Dword,
    affinity: usize,
    priority_class: Dword,
    scheduling_class: Dword,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

type WaitOrTimerCallback = unsafe extern "system" fn(*mut c_void, u8);

#[link(name = "advapi32")]
unsafe extern "system" {
    fn LookupPrivilegeValueW(system_name: *const u16, name: *const u16, luid: *mut Luid)
    -> WinBool;
    fn ConvertStringSidToSidW(string_sid: *const u16, sid: *mut Psid) -> WinBool;
    fn AllocateAndInitializeSid(
        identifier_authority: *const SidIdentifierAuthority,
        sub_authority_count: u8,
        sub_authority0: Dword,
        sub_authority1: Dword,
        sub_authority2: Dword,
        sub_authority3: Dword,
        sub_authority4: Dword,
        sub_authority5: Dword,
        sub_authority6: Dword,
        sub_authority7: Dword,
        sid: *mut Psid,
    ) -> WinBool;
    fn FreeSid(sid: Psid) -> *mut c_void;
    fn EqualSid(sid1: Psid, sid2: Psid) -> WinBool;
    fn IsValidSid(sid: Psid) -> WinBool;
    fn GetLengthSid(sid: Psid) -> Dword;
    fn GetSidIdentifierAuthority(sid: Psid) -> *const SidIdentifierAuthority;
    fn GetSidSubAuthorityCount(sid: Psid) -> *const u8;
    fn GetSidSubAuthority(sid: Psid, sub_authority: Dword) -> *const Dword;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string_sd: *const u16,
        string_sd_revision: Dword,
        security_descriptor: *mut PSecurityDescriptor,
        security_descriptor_size: *mut Dword,
    ) -> WinBool;
    fn GetSecurityDescriptorControl(
        security_descriptor: PSecurityDescriptor,
        control: *mut Word,
        revision: *mut Dword,
    ) -> WinBool;
    fn GetSecurityDescriptorSacl(
        security_descriptor: PSecurityDescriptor,
        sacl_present: *mut WinBool,
        sacl: *mut Pacl,
        sacl_defaulted: *mut WinBool,
    ) -> WinBool;
    fn GetAclInformation(
        acl: Pacl,
        acl_information: *mut c_void,
        acl_information_length: Dword,
        acl_information_class: u32,
    ) -> WinBool;
    fn GetAce(acl: Pacl, ace_index: Dword, ace: *mut *mut c_void) -> WinBool;
    fn InitializeAcl(acl: Pacl, acl_length: Dword, acl_revision: Dword) -> WinBool;
    fn AddAccessAllowedAceEx(
        acl: Pacl,
        ace_revision: Dword,
        ace_flags: Dword,
        access_mask: Dword,
        sid: Psid,
    ) -> WinBool;
    fn OpenProcessToken(
        process_handle: RawWinHandle,
        desired_access: Dword,
        token_handle: *mut RawWinHandle,
    ) -> WinBool;
    fn CreateRestrictedToken(
        existing_token_handle: RawWinHandle,
        flags: Dword,
        disable_sid_count: Dword,
        sids_to_disable: *const SidAndAttributes,
        delete_privilege_count: Dword,
        privileges_to_delete: *const LuidAndAttributes,
        restricted_sid_count: Dword,
        sids_to_restrict: *const SidAndAttributes,
        new_token_handle: *mut RawWinHandle,
    ) -> WinBool;
    fn SetTokenInformation(
        token_handle: RawWinHandle,
        token_information_class: u32,
        token_information: *const c_void,
        token_information_length: Dword,
    ) -> WinBool;
    fn GetTokenInformation(
        token_handle: RawWinHandle,
        token_information_class: u32,
        token_information: *mut c_void,
        token_information_length: Dword,
        return_length: *mut Dword,
    ) -> WinBool;
    fn CreateProcessAsUserW(
        token: RawWinHandle,
        application_name: *const u16,
        command_line: *mut u16,
        process_attributes: *const c_void,
        thread_attributes: *const c_void,
        inherit_handles: WinBool,
        creation_flags: Dword,
        environment: *const c_void,
        current_directory: *const u16,
        startup_info: *const StartupInfoW,
        process_information: *mut ProcessInformation,
    ) -> WinBool;
    fn GetNamedSecurityInfoW(
        object_name: *const u16,
        object_type: u32,
        security_info: Dword,
        psid_owner: *mut Psid,
        psid_group: *mut Psid,
        ppdacl: *mut Pacl,
        ppsacl: *mut Pacl,
        ppsecurity_descriptor: *mut PSecurityDescriptor,
    ) -> Dword;
    fn SetNamedSecurityInfoW(
        object_name: *mut u16,
        object_type: u32,
        security_info: Dword,
        psid_owner: Psid,
        psid_group: Psid,
        pdacl: Pacl,
        psacl: Pacl,
    ) -> Dword;
    fn SetEntriesInAclW(
        count_of_explicit_entries: Dword,
        list_of_explicit_entries: *const ExplicitAccessW,
        old_acl: Pacl,
        new_acl: *mut Pacl,
    ) -> Dword;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LocalFree(mem: *mut c_void) -> *mut c_void;
    fn GetCurrentProcess() -> RawWinHandle;
    fn CloseHandle(handle: RawWinHandle) -> WinBool;
    fn CreateFileW(
        file_name: *const u16,
        desired_access: Dword,
        share_mode: Dword,
        security_attributes: *const SecurityAttributes,
        creation_disposition: Dword,
        flags_and_attributes: Dword,
        template_file: RawWinHandle,
    ) -> RawWinHandle;
    fn CreatePipe(
        read_pipe: *mut RawWinHandle,
        write_pipe: *mut RawWinHandle,
        pipe_attributes: *const SecurityAttributes,
        size: Dword,
    ) -> WinBool;
    fn SetHandleInformation(object: RawWinHandle, mask: Dword, flags: Dword) -> WinBool;
    fn InitializeProcThreadAttributeList(
        attribute_list: *mut c_void,
        attribute_count: Dword,
        flags: Dword,
        size: *mut usize,
    ) -> WinBool;
    fn UpdateProcThreadAttribute(
        attribute_list: *mut c_void,
        flags: Dword,
        attribute: usize,
        value: *mut c_void,
        size: usize,
        previous_value: *mut c_void,
        return_size: *mut usize,
    ) -> WinBool;
    fn DeleteProcThreadAttributeList(attribute_list: *mut c_void);
    fn CreateProcessW(
        application_name: *const u16,
        command_line: *mut u16,
        process_attributes: *const c_void,
        thread_attributes: *const c_void,
        inherit_handles: WinBool,
        creation_flags: Dword,
        environment: *const c_void,
        current_directory: *const u16,
        startup_info: *const StartupInfoW,
        process_information: *mut ProcessInformation,
    ) -> WinBool;
    fn CreateJobObjectW(job_attributes: *const c_void, name: *const u16) -> RawWinHandle;
    fn SetInformationJobObject(
        job: RawWinHandle,
        info_class: u32,
        info: *const c_void,
        info_len: Dword,
    ) -> WinBool;
    fn AssignProcessToJobObject(job: RawWinHandle, process: RawWinHandle) -> WinBool;
    fn TerminateJobObject(job: RawWinHandle, exit_code: u32) -> WinBool;
    fn TerminateProcess(process: RawWinHandle, exit_code: u32) -> WinBool;
    fn ResumeThread(thread: RawWinHandle) -> Dword;
    fn WaitForSingleObject(handle: RawWinHandle, milliseconds: Dword) -> Dword;
    fn GetExitCodeProcess(process: RawWinHandle, exit_code: *mut Dword) -> WinBool;
    fn RegisterWaitForSingleObject(
        new_wait_object: *mut RawWinHandle,
        object: RawWinHandle,
        callback: Option<WaitOrTimerCallback>,
        context: *mut c_void,
        milliseconds: Dword,
        flags: Dword,
    ) -> WinBool;
    fn UnregisterWaitEx(wait_handle: RawWinHandle, completion_event: RawWinHandle) -> WinBool;
    fn GetVolumeInformationByHandleW(
        file: RawWinHandle,
        volume_name_buf: *mut u16,
        volume_name_size: Dword,
        volume_serial: *mut Dword,
        max_component_len: *mut Dword,
        file_system_flags: *mut Dword,
        file_system_name_buf: *mut u16,
        file_system_name_size: Dword,
    ) -> WinBool;
    fn GetFinalPathNameByHandleW(
        file: RawWinHandle,
        file_path: *mut u16,
        cch_file_path: Dword,
        flags: Dword,
    ) -> Dword;
    fn GetVolumePathNameW(
        file_name: *const u16,
        volume_path_name: *mut u16,
        cch_buffer_length: Dword,
    ) -> WinBool;
    fn GetDriveTypeW(root_path_name: *const u16) -> u32;
}

/// 独占拥有的 Win32 内核对象句柄，析构时自动调用 `CloseHandle`。
struct WinHandle(RawWinHandle);

// SAFETY: Win32 内核对象句柄（Process、Thread、Job、Token、Pipe）属于进程级句柄表项，可跨线程安全转移与访问。
unsafe impl Send for WinHandle {}
// SAFETY: 同上，只读共享内核句柄引用在 Win32 API 下线程安全。
unsafe impl Sync for WinHandle {}

impl WinHandle {
    fn new(raw: RawWinHandle) -> Option<Self> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(raw))
        }
    }

    fn as_raw(&self) -> RawWinHandle {
        self.0
    }

    fn into_raw(mut self) -> RawWinHandle {
        let raw = self.0;
        self.0 = ptr::null_mut();
        raw
    }
}

impl Drop for WinHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            let raw = self.0;
            // SAFETY: `raw` 为有效的独占 Win32 内核句柄，仅在此处关闭一次。
            let _ = unsafe { CloseHandle(raw) };
        }
    }
}

/// 由 `LocalAlloc` 分配的 Win32 内存块守卫，析构时自动调用 `LocalFree`。
struct LocalSid(Psid);

impl LocalSid {
    fn from_string(sddl_sid: &str) -> Result<Self, Error> {
        let wide_s = to_wide_nul(OsStr::new(sddl_sid));
        let mut raw: Psid = ptr::null_mut();
        // SAFETY: `wide_s` 为 NUL 结尾合法 UTF-16 缓冲区，`&mut raw` 接收由系统分配的 SID 指针。
        let ok = unsafe { ConvertStringSidToSidW(wide_s.as_ptr(), &mut raw) };
        if ok == 0 || raw.is_null() {
            return Err(Error::Setup(format!(
                "解析系统 SID {sddl_sid} 失败：{}",
                io::Error::last_os_error()
            )));
        }
        Ok(Self(raw))
    }

    fn as_psid(&self) -> Psid {
        self.0
    }
}

impl Drop for LocalSid {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let ptr = self.0;
            // SAFETY: `ptr` 由 `ConvertStringSidToSidW` 经 `LocalAlloc` 分配，仅释放一次。
            let _ = unsafe { LocalFree(ptr) };
        }
    }
}

/// 由 `AllocateAndInitializeSid` 分配的 SID 守卫，析构时调用 `FreeSid`。
struct AllocatedSid(Psid, [u32; 4]);

impl AllocatedSid {
    fn new_nt_non_unique(subs: [u32; 4]) -> Result<Self, Error> {
        let auth = SidIdentifierAuthority {
            value: [0, 0, 0, 0, 0, 5], // SECURITY_NT_AUTHORITY
        };
        let mut raw: Psid = ptr::null_mut();
        // SAFETY: `auth` 为栈上有效 `SID_IDENTIFIER_AUTHORITY`，`sub_authority_count = 5`（`21` 加 4 段 32 位哈希），成功时 `raw` 由 `FreeSid` 释放。
        let ok = unsafe {
            AllocateAndInitializeSid(
                &auth, 5, 21, subs[0], subs[1], subs[2], subs[3], 0, 0, 0, &mut raw,
            )
        };
        if ok == 0 || raw.is_null() {
            return Err(Error::Setup(format!(
                "分配隔离会话 SID 失败：{}",
                io::Error::last_os_error()
            )));
        }
        Ok(Self(raw, subs))
    }

    fn as_psid(&self) -> Psid {
        self.0
    }

    fn subauthorities(&self) -> [u32; 4] {
        self.1
    }
}

impl Drop for AllocatedSid {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let ptr = self.0;
            // SAFETY: `ptr` 由 `AllocateAndInitializeSid` 分配，按契约调用 `FreeSid` 释放。
            let _ = unsafe { FreeSid(ptr) };
        }
    }
}

struct LocalAllocGuard(*mut c_void);

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let ptr = self.0;
            // SAFETY: `ptr` 由 Win32 安全 API 经 `LocalAlloc` 分配，仅在此处释放一次。
            let _ = unsafe { LocalFree(ptr) };
        }
    }
}

struct ProcThreadAttrList {
    buf: Vec<u8>,
    initialized: bool,
}

impl ProcThreadAttrList {
    fn new(count: Dword) -> io::Result<Self> {
        let mut size: usize = 0;
        // SAFETY: 首次传入空缓冲区查询 `InitializeProcThreadAttributeList` 所需字节数。
        let _ = unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), count, 0, &mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u8; size];
        let raw_ptr = buf.as_mut_ptr().cast::<c_void>();
        // SAFETY: `buf` 大小精确等于内核刚返回的 `size` 字节，独占可写。
        let ok = unsafe { InitializeProcThreadAttributeList(raw_ptr, count, 0, &mut size) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            buf,
            initialized: true,
        })
    }

    fn as_mut_ptr(&mut self) -> *mut c_void {
        self.buf.as_mut_ptr().cast::<c_void>()
    }
}

impl Drop for ProcThreadAttrList {
    fn drop(&mut self) {
        if self.initialized {
            let raw_ptr = self.buf.as_mut_ptr().cast::<c_void>();
            // SAFETY: `raw_ptr` 已由 `InitializeProcThreadAttributeList` 成功初始化，仅在此处销毁一次。
            unsafe { DeleteProcThreadAttributeList(raw_ptr) };
        }
    }
}

pub(crate) struct SpawnedWin {
    pub(crate) child: WinChild,
    pub(crate) stdin: Option<tokio::fs::File>,
    pub(crate) stdout: Option<tokio::fs::File>,
    pub(crate) stderr: Option<tokio::fs::File>,
}

struct WinWaiting {
    rx: oneshot::Receiver<()>,
    wait_object: RawWinHandle,
    tx_ptr: *mut Option<oneshot::Sender<()>>,
}

// SAFETY: `wait_object` 为线程池注册等待句柄，`tx_ptr` 在回调单次触发与 `UnregisterWaitEx(..., INVALID_HANDLE_VALUE)` 同步栅栏之间无并发访问。
unsafe impl Send for WinWaiting {}
// SAFETY: `WinWaiting` 仅通过 `&mut self` 轮询或析构。
unsafe impl Sync for WinWaiting {}

impl Drop for WinWaiting {
    fn drop(&mut self) {
        let wait_obj = self.wait_object;
        // SAFETY: 传入 `INVALID_HANDLE_VALUE` 令内核阻塞等待任何在途线程池回调执行完毕后再返回，消除 `tx_ptr` 释放竞态。
        let _ = unsafe { UnregisterWaitEx(wait_obj, INVALID_HANDLE_VALUE) };
        let ptr = self.tx_ptr;
        // SAFETY: `UnregisterWaitEx` 已确保回调不再访问 `ptr`，且 `ptr` 由 `Box::into_raw` 创建，仅在此处回收一次。
        let boxed = unsafe { Box::from_raw(ptr) };
        drop(boxed);
    }
}

unsafe extern "system" fn process_wait_callback(context: *mut c_void, _timer_fired: u8) {
    let slot_ptr = context.cast::<Option<oneshot::Sender<()>>>();
    // SAFETY: `WT_EXECUTEONLYONCE` 保证该回调对同一注册至多执行一次，且在 `UnregisterWaitEx(..., INVALID_HANDLE_VALUE)` 返回前独占访问 `slot_ptr`。
    let sender = unsafe { (*slot_ptr).take() };
    if let Some(tx) = sender {
        let _ = tx.send(());
    }
}

pub(crate) struct WinChild {
    // 字段顺序：析构完 `WinChild::drop` 后，先注销 `waiting`，再关闭 `process` 与 `job` 句柄。
    waiting: Option<WinWaiting>,
    process: WinHandle,
    job: WinHandle,
    pid: u32,
    exited: Option<ExitStatus>,
    kill_on_drop: bool,
}

impl fmt::Debug for WinChild {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinChild")
            .field("pid", &self.pid)
            .field("exited", &self.exited)
            .field("kill_on_drop", &self.kill_on_drop)
            .finish()
    }
}

impl WinChild {
    pub(crate) fn id(&self) -> Option<u32> {
        if self.exited.is_some() {
            None
        } else {
            Some(self.pid)
        }
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.exited {
            return Ok(Some(status));
        }
        let proc_h = self.process.as_raw();
        // SAFETY: `proc_h` 为有效子进程句柄，超时 `0` 非阻塞探测进程信号状态。
        let waited = unsafe { WaitForSingleObject(proc_h, 0) };
        if waited != WAIT_OBJECT_0 {
            return Ok(None);
        }
        let mut code: Dword = 0;
        // SAFETY: `proc_h` 已处于终止态，`&mut code` 为有效栈上写入地址。
        let ok = unsafe { GetExitCodeProcess(proc_h, &mut code) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let status = ExitStatus::from_raw(code);
        self.exited = Some(status);
        self.waiting = None;
        Ok(Some(status))
    }

    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        WaitFuture { child: self }.await
    }

    pub(crate) async fn terminate_tree(&mut self, wait_limit: Duration) {
        self.terminate_job_now();
        let _ = tokio::time::timeout(wait_limit, self.wait()).await;
    }

    pub(crate) fn terminate_tree_sync(&mut self, wait_limit: Duration) {
        self.terminate_job_now();
        if self.exited.is_some() {
            return;
        }
        let ms = Dword::try_from(wait_limit.as_millis()).unwrap_or(5_000);
        let proc_h = self.process.as_raw();
        // SAFETY: `proc_h` 为有效子进程句柄，阻塞等待进程树退出或超时。
        let _ = unsafe { WaitForSingleObject(proc_h, ms) };
        let _ = self.try_wait();
    }

    fn terminate_job_now(&self) {
        if self.exited.is_some() {
            return;
        }
        let job_h = self.job.as_raw();
        // SAFETY: `job_h` 为绑定了该子进程树的独立 Job Object 句柄，内核原子终止 Job 内全部进程。
        let ok = unsafe { TerminateJobObject(job_h, 1) };
        if ok == 0 {
            let proc_h = self.process.as_raw();
            // SAFETY: 兜底直接终止主子进程句柄。
            let _ = unsafe { TerminateProcess(proc_h, 1) };
        }
    }
}

impl Drop for WinChild {
    fn drop(&mut self) {
        // 先注销线程池等待对象，确保回调在句柄关闭前完全退出
        self.waiting = None;
        if self.kill_on_drop
            && self.exited.is_none()
            && let Ok(None) = self.try_wait()
        {
            self.terminate_job_now();
        }
    }
}

struct WaitFuture<'a> {
    child: &'a mut WinChild,
}

impl Future for WaitFuture<'_> {
    type Output = io::Result<ExitStatus>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let child = &mut *self.child;
        loop {
            if let Some(ref mut w) = child.waiting {
                match Pin::new(&mut w.rx).poll(cx) {
                    Poll::Ready(Ok(())) => {}
                    Poll::Ready(Err(_)) => {}
                    Poll::Pending => return Poll::Pending,
                }
                child.waiting = None;
                if let Some(status) = child.try_wait()? {
                    return Poll::Ready(Ok(status));
                }
            }

            if let Some(status) = child.try_wait()? {
                return Poll::Ready(Ok(status));
            }

            let (tx, rx) = oneshot::channel();
            let tx_ptr = Box::into_raw(Box::new(Some(tx)));
            let mut wait_object: RawWinHandle = ptr::null_mut();
            let proc_h = child.process.as_raw();
            let ctx_void = tx_ptr.cast::<c_void>();
            // SAFETY: `proc_h` 在 `WinWaiting::drop` 调用 `UnregisterWaitEx` 之前始终存活（由结构体字段顺序与 `WinChild::drop` 保证），`ctx_void` 指向独占堆内存。
            let ok = unsafe {
                RegisterWaitForSingleObject(
                    &mut wait_object,
                    proc_h,
                    Some(process_wait_callback),
                    ctx_void,
                    INFINITE,
                    WT_EXECUTEINWAITTHREAD | WT_EXECUTEONLYONCE,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                // SAFETY: 注册失败时回调绝不会触发，立即回收刚分配的 `tx_ptr`。
                let reclaimed = unsafe { Box::from_raw(tx_ptr) };
                drop(reclaimed);
                return Poll::Ready(Err(err));
            }
            child.waiting = Some(WinWaiting {
                rx,
                wait_object,
                tx_ptr,
            });
        }
    }
}

/// 探测当前 Windows 进程环境是否支持构建受限主令牌与低完整性级别。
pub(crate) fn detect() -> Support {
    match probe_restricted_token_capability() {
        Ok(()) => Support::Supported(Backend::WindowsRestrictedToken),
        Err(_) => Support::Unsupported(UnsupportedReason::WindowsTokenUnavailable),
    }
}

/// 探测给定数据目录路径所在卷是否为支持持久本地文件权限（`FILE_PERSISTENT_ACLS` 且非远程 SMB/网络卷）的本地卷。
pub(crate) fn detect_for_path(data_path: &Path) -> Support {
    let base = detect();
    let Support::Supported(backend) = base else {
        return base;
    };
    match existing_ancestor_supports_acls(data_path) {
        Ok(true) => Support::Supported(backend),
        Ok(false) | Err(_) => Support::Unsupported(UnsupportedReason::FilesystemLacksAcls),
    }
}

fn probe_restricted_token_capability() -> Result<(), Error> {
    let host = HostTokenContext::capture()?;
    let _token = host.build_restricted_token(&[])?;
    Ok(())
}

/// 将宿主私有路径收紧为仅 `SYSTEM`、`Administrators` 与当前进程用户可完全控制的受保护 DACL（不支持持久 ACL 的卷直接放行）。
pub(crate) fn restrict_path_to_current_user(path: &Path) -> io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    if !volume_supports_persistent_acls(path)? {
        return Ok(());
    }
    let host = HostTokenContext::capture().map_err(|e| io::Error::other(e.to_string()))?;
    ensure_owner_only_protected_acl(path, host.user_sid())
        .map_err(|e| io::Error::other(e.to_string()))
}

pub(crate) fn spawn(spec: &SpawnSpec, policy: Option<&Policy>) -> Result<SpawnedWin, SpawnError> {
    let sandbox_token = if let Some(policy) = policy {
        match crate::support() {
            Support::Unsupported(reason) => {
                return Err(SpawnError::Sandbox(Error::Unsupported(reason)));
            }
            Support::Supported(_) => {}
        }
        Some(prepare_policy_and_token(policy)?)
    } else {
        None
    };

    let program_path = if let Some(policy) = policy {
        policy.effective_program(&spec.program)
    } else {
        spec.program.clone()
    };

    let prog_units = to_wide_no_nul(program_path.as_os_str());
    let args_units: Vec<Vec<u16>> = spec
        .args
        .iter()
        .map(|a| to_wide_no_nul(a.as_os_str()))
        .collect();
    let mut cmd_line = encode_command_line_utf16(&prog_units, &args_units)?;
    let app_name = to_wide_nul(program_path.as_os_str());

    let mut env_block = build_env_block_utf16(
        spec.env_clear,
        std::env::vars_os(),
        &spec.env_remove,
        &spec.envs,
        to_wide_no_nul,
    )?;

    let cwd_wide = spec
        .current_dir
        .as_ref()
        .map(|dir| to_wide_nul(dir.as_os_str()));

    let allow_fork = policy.is_none_or(|p| p.allow_fork);
    let job = create_kill_on_close_job(allow_fork)?;

    let (in_parent, in_child) = setup_stdio_pair(spec.stdin, true)?;
    let (out_parent, out_child) = setup_stdio_pair(spec.stdout, false)?;
    let (err_parent, err_child) = setup_stdio_pair(spec.stderr, false)?;

    let inherit_guard = SPAWN_INHERIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    set_handle_inheritable(in_child.as_raw(), true)?;
    set_handle_inheritable(out_child.as_raw(), true)?;
    set_handle_inheritable(err_child.as_raw(), true)?;

    let mut handle_list = Vec::with_capacity(3);
    for h in [in_child.as_raw(), out_child.as_raw(), err_child.as_raw()] {
        if !handle_list.contains(&h) {
            handle_list.push(h);
        }
    }

    let mut attr_list = ProcThreadAttrList::new(1)?;
    let attr_ptr = attr_list.as_mut_ptr();
    let handles_ptr = handle_list.as_mut_ptr().cast::<c_void>();
    let handles_bytes = handle_list.len() * core::mem::size_of::<RawWinHandle>();
    // SAFETY: `attr_ptr` 已初始化容量 1，`handle_list` 在 `CreateProcess*` 调用完成前保持栈上存活不变。
    let up_ok = unsafe {
        UpdateProcThreadAttribute(
            attr_ptr,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            handles_ptr,
            handles_bytes,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if up_ok == 0 {
        return Err(SpawnError::Process(io::Error::last_os_error()));
    }

    let si_ex = StartupInfoExW {
        startup_info: StartupInfoW {
            cb: core::mem::size_of::<StartupInfoExW>() as Dword,
            reserved: ptr::null_mut(),
            desktop: ptr::null_mut(),
            title: ptr::null_mut(),
            x: 0,
            y: 0,
            x_size: 0,
            y_size: 0,
            x_count_chars: 0,
            y_count_chars: 0,
            fill_attribute: 0,
            flags: STARTF_USESTDHANDLES,
            show_window: 0,
            cb_reserved2: 0,
            lp_reserved2: ptr::null_mut(),
            std_input: in_child.as_raw(),
            std_output: out_child.as_raw(),
            std_error: err_child.as_raw(),
        },
        attribute_list: attr_ptr,
    };

    let mut pi = ProcessInformation {
        process: ptr::null_mut(),
        thread: ptr::null_mut(),
        process_id: 0,
        thread_id: 0,
    };

    let cwd_ptr = cwd_wide.as_ref().map_or(ptr::null(), Vec::as_ptr);
    let env_ptr = env_block.as_mut_ptr().cast::<c_void>();

    let created = if let Some(ref restricted_tok) = sandbox_token {
        // 统一使用 `CREATE_NO_WINDOW`（配合含 `instance_sid` 的 `TokenDefaultDacl` 与 `LogonSessionSid`），
        // 为隔离进程附着隐藏伪控制台，防止 `#![windows_subsystem = "windows"]` GUI 主程序下插件派生 `qjs.exe` 等 CUI 孙进程弹出可见控制台黑框。
        let flags = CREATE_SUSPENDED
            | CREATE_NO_WINDOW
            | EXTENDED_STARTUPINFO_PRESENT
            | CREATE_UNICODE_ENVIRONMENT;
        let tok_h = restricted_tok.as_raw();
        // SAFETY: `tok_h` 为有效受限主令牌，所有 UTF-16 参数、`STARTUPINFOEXW` 与属性列表均合法对齐且在调用期间存活。
        unsafe {
            CreateProcessAsUserW(
                tok_h,
                app_name.as_ptr(),
                cmd_line.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                1,
                flags,
                env_ptr,
                cwd_ptr,
                &si_ex.startup_info,
                &mut pi,
            )
        }
    } else {
        let flags = CREATE_SUSPENDED
            | CREATE_NO_WINDOW
            | EXTENDED_STARTUPINFO_PRESENT
            | CREATE_UNICODE_ENVIRONMENT;
        // SAFETY: 所有 UTF-16 参数、`STARTUPINFOEXW` 与属性列表均合法对齐且在调用期间存活。
        unsafe {
            CreateProcessW(
                app_name.as_ptr(),
                cmd_line.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                1,
                flags,
                env_ptr,
                cwd_ptr,
                &si_ex.startup_info,
                &mut pi,
            )
        }
    };

    if created == 0 {
        let err = io::Error::last_os_error();
        drop(inherit_guard);
        return Err(SpawnError::Process(err));
    }

    // 立即将返回的进程与主线程句柄纳入 RAII 守卫，并关闭父进程持有的子进程端标准流副本
    let proc_handle = WinHandle::new(pi.process)
        .ok_or_else(|| io::Error::other("CreateProcess 返回了空进程句柄"))?;
    let thread_handle = WinHandle::new(pi.thread).ok_or_else(|| {
        let raw_p = proc_handle.as_raw();
        // SAFETY: 线程句柄异常时立即终止刚创建的挂起进程。
        let _ = unsafe { TerminateProcess(raw_p, 1) };
        io::Error::other("CreateProcess 返回了空主线程句柄")
    })?;
    drop(in_child);
    drop(out_child);
    drop(err_child);
    drop(attr_list);
    drop(inherit_guard);

    // 在主线程仍处于 `CREATE_SUSPENDED` 时无竞态绑定 Job Object
    let job_raw = job.as_raw();
    let proc_raw = proc_handle.as_raw();
    // SAFETY: `job_raw` 与 `proc_raw` 均为刚创建的有效内核句柄，子进程尚未执行任何指令。
    let assigned = unsafe { AssignProcessToJobObject(job_raw, proc_raw) };
    if assigned == 0 {
        let assign_err = io::Error::last_os_error();
        // SAFETY: 绑定 Job 失败时绝不放行未受管子进程，立即终止挂起进程。
        let _ = unsafe { TerminateProcess(proc_raw, 1) };
        return Err(SpawnError::Sandbox(Error::Setup(format!(
            "绑定插件进程至 Job Object 失败：{assign_err}"
        ))));
    }

    let thread_raw = thread_handle.as_raw();
    // SAFETY: `thread_raw` 为挂起状态的子进程主线程句柄，绑定 Job 完成后唤醒执行。
    let resumed = unsafe { ResumeThread(thread_raw) };
    if resumed == Dword::MAX {
        let resume_err = io::Error::last_os_error();
        // SAFETY: 唤醒主线程失败时立即经 Job 终止挂起进程。
        let _ = unsafe { TerminateJobObject(job_raw, 1) };
        return Err(SpawnError::Process(resume_err));
    }
    drop(thread_handle);

    Ok(SpawnedWin {
        child: WinChild {
            waiting: None,
            process: proc_handle,
            job,
            pid: pi.process_id,
            exited: None,
            kill_on_drop: spec.kill_on_drop,
        },
        stdin: in_parent.map(win_handle_to_tokio_file),
        stdout: out_parent.map(win_handle_to_tokio_file),
        stderr: err_parent.map(win_handle_to_tokio_file),
    })
}

fn win_handle_to_tokio_file(handle: WinHandle) -> tokio::fs::File {
    let raw = handle.into_raw();
    // SAFETY: `raw` 为独占拥有的匿名管道父进程端句柄，所有权完整移交给 `std::fs::File`。
    let std_file = unsafe { std::fs::File::from_raw_handle(raw) };
    tokio::fs::File::from_std(std_file)
}

fn create_kill_on_close_job(allow_fork: bool) -> Result<WinHandle, SpawnError> {
    // SAFETY: 创建匿名独立 Job Object，无需外部指针参数。
    let raw_job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    let job = WinHandle::new(raw_job).ok_or_else(|| {
        SpawnError::Sandbox(Error::Setup(format!(
            "创建 Job Object 失败：{}",
            io::Error::last_os_error()
        )))
    })?;
    let mut info = JobObjectExtendedLimitInformation::default();
    // 刻意不开启 `JOB_OBJECT_LIMIT_BREAKAWAY_OK` 或 `SILENT_BREAKAWAY_OK`，杜绝子进程脱离进程树回收
    info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if !allow_fork {
        info.basic_limit_information.limit_flags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        info.basic_limit_information.active_process_limit = 1;
    }
    let job_raw = job.as_raw();
    let info_ptr = (&raw const info).cast::<c_void>();
    let info_size = core::mem::size_of::<JobObjectExtendedLimitInformation>() as Dword;
    // SAFETY: `job_raw` 有效，`info_ptr` 与 `info_size` 精确匹配 `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`。
    let ok = unsafe {
        SetInformationJobObject(
            job_raw,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
            info_ptr,
            info_size,
        )
    };
    if ok == 0 {
        return Err(SpawnError::Sandbox(Error::Setup(format!(
            "配置 Job Object KILL_ON_JOB_CLOSE 失败：{}",
            io::Error::last_os_error()
        ))));
    }
    Ok(job)
}

fn setup_stdio_pair(mode: StdioMode, is_stdin: bool) -> io::Result<(Option<WinHandle>, WinHandle)> {
    match mode {
        StdioMode::Piped => {
            let mut read_raw: RawWinHandle = ptr::null_mut();
            let mut write_raw: RawWinHandle = ptr::null_mut();
            // SAFETY: 传入空 `lpPipeAttributes` 使双端初始均不可继承，杜绝跨线程意外继承父进程端。
            let ok = unsafe { CreatePipe(&mut read_raw, &mut write_raw, ptr::null(), 0) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let read_h = WinHandle::new(read_raw)
                .ok_or_else(|| io::Error::other("CreatePipe 返回了空读句柄"))?;
            let write_h = WinHandle::new(write_raw)
                .ok_or_else(|| io::Error::other("CreatePipe 返回了空写句柄"))?;
            if is_stdin {
                Ok((Some(write_h), read_h))
            } else {
                Ok((Some(read_h), write_h))
            }
        }
        StdioMode::Null => {
            let nul = to_wide_nul(OsStr::new("NUL"));
            let access = if is_stdin {
                GENERIC_READ
            } else {
                GENERIC_WRITE
            };
            // SAFETY: `nul` 为合法 NUL 结尾设备名 `"NUL"`，打开初始不可继承的空设备句柄。
            let raw = unsafe {
                CreateFileW(
                    nul.as_ptr(),
                    access,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    ptr::null_mut(),
                )
            };
            let child_h = WinHandle::new(raw).ok_or_else(io::Error::last_os_error)?;
            Ok((None, child_h))
        }
    }
}

fn set_handle_inheritable(handle: RawWinHandle, inheritable: bool) -> io::Result<()> {
    let flags = if inheritable { HANDLE_FLAG_INHERIT } else { 0 };
    // SAFETY: `handle` 为当前进程持有的有效管道或设备句柄，仅修改 `HANDLE_FLAG_INHERIT` 标志位。
    let ok = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, flags) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// 捕获宿主当前进程令牌的用户 SID、登录会话 SID、待禁用特权组与待移除特权。
struct HostTokenContext {
    token: WinHandle,
    user_buf: Vec<u8>,
    groups_buf: Vec<u8>,
    privs_to_delete: Vec<LuidAndAttributes>,
    user_sid: Psid,
    user_sid_bytes: Vec<u8>,
    machine_prefix: Option<(u32, u32, u32)>,
    logon_sid: Psid,
}

impl HostTokenContext {
    fn capture() -> Result<Self, Error> {
        // SAFETY: `GetCurrentProcess` 返回当前进程伪句柄，无需关闭。
        let cur_proc = unsafe { GetCurrentProcess() };
        let mut raw_tok: RawWinHandle = ptr::null_mut();
        // SAFETY: 打开当前进程访问令牌用于只读查询与 `CreateRestrictedToken` 派生。
        let ok = unsafe { OpenProcessToken(cur_proc, TOKEN_OPEN_MASK, &mut raw_tok) };
        let token =
            WinHandle::new(if ok != 0 { raw_tok } else { ptr::null_mut() }).ok_or_else(|| {
                Error::Setup(format!(
                    "打开当前进程令牌失败：{}",
                    io::Error::last_os_error()
                ))
            })?;

        let user_buf = query_token_info(token.as_raw(), TOKEN_USER_CLASS, "TokenUser")?;
        if user_buf.len() < core::mem::size_of::<SidAndAttributes>() {
            return Err(Error::Setup("TokenUser 缓冲区长度不足".to_owned()));
        }
        let user_attr_ptr = user_buf.as_ptr().cast::<SidAndAttributes>();
        // SAFETY: `user_buf` 由内核填充 `TOKEN_USER`（首字段为对齐的 `SID_AND_ATTRIBUTES`），且在 `Self` 存活期间保持有效。
        let user_sid = unsafe { (*user_attr_ptr).sid };
        let (user_sid_bytes, machine_prefix) = inspect_sid_bytes(user_sid)?;

        let groups_buf = query_token_info(token.as_raw(), TOKEN_GROUPS_CLASS, "TokenGroups")?;
        let groups = parse_token_groups(&groups_buf)?;
        let logon_sid = groups
            .iter()
            .find(|g| (g.attributes & SE_GROUP_LOGON_ID) != 0)
            .map(|g| g.sid)
            .unwrap_or(ptr::null_mut());

        let privs_buf =
            query_token_info(token.as_raw(), TOKEN_PRIVILEGES_CLASS, "TokenPrivileges")?;
        let privs = parse_token_privileges(&privs_buf)?;

        let change_notify_name = to_wide_nul(OsStr::new("SeChangeNotifyPrivilege"));
        let mut change_notify = Luid {
            low_part: 0,
            high_part: 0,
        };
        // SAFETY: `change_notify_name` 为合法 NUL 结尾特权常量名，本地查询其 LUID。
        let has_cn = unsafe {
            LookupPrivilegeValueW(ptr::null(), change_notify_name.as_ptr(), &mut change_notify)
        } != 0;

        let privs_to_delete: Vec<LuidAndAttributes> = privs
            .iter()
            .copied()
            .filter(|p| {
                !(has_cn
                    && p.luid.low_part == change_notify.low_part
                    && p.luid.high_part == change_notify.high_part)
            })
            .collect();

        Ok(Self {
            token,
            user_buf,
            groups_buf,
            privs_to_delete,
            user_sid,
            user_sid_bytes,
            machine_prefix,
            logon_sid,
        })
    }

    fn user_sid(&self) -> Psid {
        let _ = &self.user_buf;
        self.user_sid
    }

    fn logon_sid(&self) -> Psid {
        let _ = &self.groups_buf;
        self.logon_sid
    }

    fn derive_sid(&self, role_tag: &[u8], canonical_path: &Path) -> Result<AllocatedSid, Error> {
        let subs = derive_sandbox_subauthorities(
            &self.user_sid_bytes,
            self.machine_prefix,
            role_tag,
            canonical_path,
        );
        AllocatedSid::new_nt_non_unique(subs)
    }

    /// 构造低完整性级别（Low IL）且包含 `RestrictedSids` 白名单的受限主令牌。
    fn build_restricted_token(&self, sandbox_sids: &[AllocatedSid]) -> Result<WinHandle, Error> {
        let sid_everyone = LocalSid::from_string("S-1-1-0")?;
        let sid_users = LocalSid::from_string("S-1-5-32-545")?;
        let sid_restricted = LocalSid::from_string("S-1-5-12")?;
        let sid_authenticated = LocalSid::from_string("S-1-5-11")?;
        let sid_interactive = LocalSid::from_string("S-1-5-4")?;
        let sid_console = LocalSid::from_string("S-1-2-1")?;
        let sid_local = LocalSid::from_string("S-1-2-0")?;
        let sid_local_acct = LocalSid::from_string("S-1-5-113")?;
        let sid_system = LocalSid::from_string("S-1-5-18")?;
        let sid_admins = LocalSid::from_string("S-1-5-32-544")?;
        let inst_seq = INSTANCE_SID_SEQ.fetch_add(1, Ordering::Relaxed);
        let instance_sid = self.derive_sid(
            b"inst",
            Path::new(&format!("pid-{}-seq-{inst_seq}", std::process::id())),
        )?;

        let keep_normal = [
            sid_everyone.as_psid(),
            sid_users.as_psid(),
            sid_authenticated.as_psid(),
            sid_interactive.as_psid(),
            sid_console.as_psid(),
            sid_local.as_psid(),
            sid_local_acct.as_psid(),
        ];

        // 禁用除基础会话组与登录会话 SID 以外的所有附加组（含 BUILTIN\Administrators S-1-5-32-544、S-1-5-114 及任何域管理组）
        let groups = parse_token_groups(&self.groups_buf)?;
        let mut sids_to_disable: Vec<SidAndAttributes> = Vec::new();
        for g in groups {
            if (g.attributes & SE_GROUP_INTEGRITY) != 0 || (g.attributes & SE_GROUP_LOGON_ID) != 0 {
                continue;
            }
            if keep_normal
                .iter()
                .any(|&allowed| sids_equal(g.sid, allowed))
            {
                continue;
            }
            sids_to_disable.push(SidAndAttributes {
                sid: g.sid,
                attributes: 0,
            });
        }

        // RestrictedSids 第二重白名单：绝不包含 `self.user_sid`，仅包含最小系统读取组、登录会话 SID、本实例唯一 SID 与显式授权路径 SID
        let mut restrict_list: Vec<SidAndAttributes> = Vec::with_capacity(5 + sandbox_sids.len());
        for base in [
            sid_everyone.as_psid(),
            sid_users.as_psid(),
            sid_restricted.as_psid(),
            instance_sid.as_psid(),
        ] {
            restrict_list.push(SidAndAttributes {
                sid: base,
                attributes: 0,
            });
        }
        if !self.logon_sid.is_null() {
            restrict_list.push(SidAndAttributes {
                sid: self.logon_sid,
                attributes: 0,
            });
        }
        for s in sandbox_sids {
            restrict_list.push(SidAndAttributes {
                sid: s.as_psid(),
                attributes: 0,
            });
        }

        let mut raw_restricted: RawWinHandle = ptr::null_mut();
        let tok_raw = self.token.as_raw();
        let dis_ptr = if sids_to_disable.is_empty() {
            ptr::null()
        } else {
            sids_to_disable.as_ptr()
        };
        let priv_ptr = if self.privs_to_delete.is_empty() {
            ptr::null()
        } else {
            self.privs_to_delete.as_ptr()
        };
        // SAFETY: 输入令牌与所有 `SidAndAttributes` / `LuidAndAttributes` 数组均在当前作用域内有效且只读。
        let ok = unsafe {
            CreateRestrictedToken(
                tok_raw,
                LUA_TOKEN,
                sids_to_disable.len() as Dword,
                dis_ptr,
                self.privs_to_delete.len() as Dword,
                priv_ptr,
                restrict_list.len() as Dword,
                restrict_list.as_ptr(),
                &mut raw_restricted,
            )
        };
        let restricted = WinHandle::new(if ok != 0 {
            raw_restricted
        } else {
            ptr::null_mut()
        })
        .ok_or_else(|| {
            Error::Setup(format!(
                "创建受限主令牌失败：{}",
                io::Error::last_os_error()
            ))
        })?;

        // 将完整性级别降为 Low Mandatory Level（S-1-16-4096）
        let low_il = LocalSid::from_string("S-1-16-4096")?;
        let low_psid = low_il.as_psid();
        // SAFETY: `low_psid` 由 `ConvertStringSidToSidW` 刚校验生成。
        let sid_len = unsafe { GetLengthSid(low_psid) };
        let tml = TokenMandatoryLabel {
            label: SidAndAttributes {
                sid: low_psid,
                attributes: SE_GROUP_INTEGRITY,
            },
        };
        let tml_ptr = (&raw const tml).cast::<c_void>();
        let tml_len = core::mem::size_of::<TokenMandatoryLabel>() as Dword + sid_len;
        let rest_raw = restricted.as_raw();
        // SAFETY: `rest_raw` 具备 `TOKEN_ADJUST_DEFAULT` 权限，`tml_ptr` 与 `tml_len` 符合 `TOKEN_MANDATORY_LABEL` 契约。
        let il_ok =
            unsafe { SetTokenInformation(rest_raw, TOKEN_INTEGRITY_LEVEL_CLASS, tml_ptr, tml_len) };
        if il_ok == 0 {
            return Err(Error::Setup(format!(
                "设置受限令牌低完整性级别失败：{}",
                io::Error::last_os_error()
            )));
        }

        // 更新受限令牌的 `TokenDefaultDacl`，加入本实例唯一的 `instance_sid`：
        // 使沙盒进程调用 `CreatePipe(NULL, 0)` / `CreateEvent(NULL, ...)`（如派生 `qjs` 等孙进程管道）能通过自身双重 DACL 校验，
        // 同时既不向其他沙盒进程暴露本实例内核对象，也不改变 NTFS 可写槽目录的继承权限。
        let mut default_dacl_words = build_exact_dacl(&[
            (sid_system.as_psid(), GENERIC_ALL, INHERIT_NONE),
            (sid_admins.as_psid(), GENERIC_ALL, INHERIT_NONE),
            (self.user_sid, GENERIC_ALL, INHERIT_NONE),
            (instance_sid.as_psid(), GENERIC_ALL, INHERIT_NONE),
        ])?;
        let tdd = TokenDefaultDacl {
            default_dacl: default_dacl_words.as_mut_ptr().cast::<c_void>(),
        };
        let tdd_ptr = (&raw const tdd).cast::<c_void>();
        let tdd_len = core::mem::size_of::<TokenDefaultDacl>() as Dword;
        // SAFETY: `rest_raw` 具备 `TOKEN_ADJUST_DEFAULT` 权限，`tdd` 与 `default_dacl_words` 在调用期间有效。
        let dacl_ok =
            unsafe { SetTokenInformation(rest_raw, TOKEN_DEFAULT_DACL_CLASS, tdd_ptr, tdd_len) };
        if dacl_ok == 0 {
            return Err(Error::Setup(format!(
                "设置受限令牌默认 DACL 失败：{}",
                io::Error::last_os_error()
            )));
        }

        Ok(restricted)
    }
}

fn prepare_policy_and_token(policy: &Policy) -> Result<WinHandle, Error> {
    let host = HostTokenContext::capture()?;
    let mut sandbox_sids: Vec<AllocatedSid> = Vec::new();
    let mut covered_exec_dirs: Vec<PathBuf> = Vec::new();

    for dir in &policy.read_exec_dirs {
        let canon = canonicalize_required(dir, "打开运行时目录")?;
        covered_exec_dirs.push(canon.clone());
        if volume_supports_persistent_acls(&canon).map_err(|source| Error::Io {
            action: "检查运行时磁盘权限能力",
            path: canon.clone(),
            source,
        })? {
            let sid = host.derive_sid(b"rx", &canon)?;
            ensure_readonly_acl(
                &canon,
                host.user_sid(),
                host.logon_sid(),
                sid.as_psid(),
                ReadonlyAclSpec {
                    grant_generic: GENERIC_READ | GENERIC_EXECUTE,
                    required_specific: RX_SPECIFIC_MASK,
                    inherit_flags: INHERIT_OI_CI,
                    protected_mode: ProtectedSubtreeMode::RespectOwnerProtected,
                    cache_key: Some((canon.clone(), sid.subauthorities())),
                },
            )?;
            sandbox_sids.push(sid);
        }
    }

    for dir in &policy.read_map_dirs {
        if !dir.exists() {
            continue;
        }
        let canon = canonicalize_required(dir, "打开依赖库目录")?;
        if volume_supports_persistent_acls(&canon).map_err(|source| Error::Io {
            action: "检查依赖库磁盘权限能力",
            path: canon.clone(),
            source,
        })? {
            let sid = host.derive_sid(b"rx", &canon)?;
            ensure_readonly_acl(
                &canon,
                host.user_sid(),
                host.logon_sid(),
                sid.as_psid(),
                ReadonlyAclSpec {
                    grant_generic: GENERIC_READ | GENERIC_EXECUTE,
                    required_specific: RX_SPECIFIC_MASK,
                    inherit_flags: INHERIT_OI_CI,
                    protected_mode: ProtectedSubtreeMode::RepairAll,
                    cache_key: None,
                },
            )?;
            sandbox_sids.push(sid);
        }
    }

    for dir in &policy.read_only_dirs {
        let canon = canonicalize_required(dir, "打开只读沙盒目录")?;
        if volume_supports_persistent_acls(&canon).map_err(|source| Error::Io {
            action: "检查只读目录磁盘权限能力",
            path: canon.clone(),
            source,
        })? {
            let sid = host.derive_sid(b"ro", &canon)?;
            ensure_readonly_acl(
                &canon,
                host.user_sid(),
                host.logon_sid(),
                sid.as_psid(),
                ReadonlyAclSpec {
                    grant_generic: GENERIC_READ,
                    required_specific: RO_SPECIFIC_MASK,
                    inherit_flags: INHERIT_OI_CI,
                    protected_mode: ProtectedSubtreeMode::RespectOwnerProtected,
                    cache_key: None,
                },
            )?;
            sandbox_sids.push(sid);
        }
    }

    for file in &policy.read_only_files {
        let canon = canonicalize_required(file, "打开只读沙盒文件")?;
        if volume_supports_persistent_acls(&canon).map_err(|source| Error::Io {
            action: "检查只读文件磁盘权限能力",
            path: canon.clone(),
            source,
        })? {
            let sid = host.derive_sid(b"rf", &canon)?;
            ensure_readonly_acl(
                &canon,
                host.user_sid(),
                host.logon_sid(),
                sid.as_psid(),
                ReadonlyAclSpec {
                    grant_generic: GENERIC_READ,
                    required_specific: RO_SPECIFIC_MASK,
                    inherit_flags: INHERIT_NONE,
                    protected_mode: ProtectedSubtreeMode::RespectOwnerProtected,
                    cache_key: None,
                },
            )?;
            sandbox_sids.push(sid);
        }
    }

    for file in &policy.read_exec_files {
        let canon = canonicalize_required(file, "打开可执行文件")?;
        if covered_exec_dirs.iter().any(|d| canon.starts_with(d)) {
            continue;
        }
        if volume_supports_persistent_acls(&canon).map_err(|source| Error::Io {
            action: "检查可执行文件磁盘权限能力",
            path: canon.clone(),
            source,
        })? {
            let sid = host.derive_sid(b"fx", &canon)?;
            ensure_readonly_acl(
                &canon,
                host.user_sid(),
                host.logon_sid(),
                sid.as_psid(),
                ReadonlyAclSpec {
                    grant_generic: GENERIC_READ | GENERIC_EXECUTE,
                    required_specific: RX_SPECIFIC_MASK,
                    inherit_flags: INHERIT_NONE,
                    protected_mode: ProtectedSubtreeMode::RespectOwnerProtected,
                    cache_key: None,
                },
            )?;
            sandbox_sids.push(sid);
        }
    }

    let mut existing_rw: Vec<(PathBuf, PathBuf)> = Vec::new();
    for dir in &policy.read_write_dirs {
        match std::fs::symlink_metadata(dir) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(Error::Io {
                    action: "检查可写沙盒目录状态",
                    path: dir.clone(),
                    source,
                });
            }
        }
        let abs = std::path::absolute(dir).map_err(|source| Error::Io {
            action: "解析可写沙盒目录绝对路径",
            path: dir.clone(),
            source,
        })?;
        existing_rw.push((dir.clone(), abs));
    }

    // 若策略中存在词法父子前缀关系（如 `<cache_dir>` 与 `<cache_dir>/staging/task-<id>`），
    // 逐级核验从父目录到子目录的每一级中间分量均无符号链接或 NTFS Junction 重解析点。
    for (_, parent_abs) in &existing_rw {
        for (child_orig, child_abs) in &existing_rw {
            if child_abs != parent_abs && child_abs.starts_with(parent_abs) {
                crate::file_verify::verify_no_reparse_under(parent_abs, child_abs).map_err(
                    |err| Error::InvalidPath {
                        path: child_orig.clone(),
                        reason: err.to_string(),
                    },
                )?;
            }
        }
    }

    let mut verified_rw: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::with_capacity(existing_rw.len());
    for (orig, abs) in existing_rw {
        let canon =
            crate::file_verify::canonicalize_existing_dir_no_reparse(&abs).map_err(|err| {
                Error::InvalidPath {
                    path: orig.clone(),
                    reason: err.to_string(),
                }
            })?;
        verified_rw.push((orig, abs, canon));
    }

    for (_, parent_abs, parent_canon) in &verified_rw {
        for (child_orig, child_abs, child_canon) in &verified_rw {
            if child_abs != parent_abs
                && child_abs.starts_with(parent_abs)
                && !child_canon.starts_with(parent_canon)
            {
                return Err(Error::InvalidPath {
                    path: child_orig.clone(),
                    reason: format!(
                        "可写子目录规范路径 {} 逃逸出父沙盒目录 {}",
                        child_canon.display(),
                        parent_canon.display()
                    ),
                });
            }
        }
    }

    // 若某个可写目录已被同一策略中的祖先目录覆盖（如 `<cache_dir>` 与 `<cache_dir>/staging/task-<id>`），
    // 上方已核验父子路径间无重解析点，直接沿用祖先的 W^X 继承即可，避免子目录另设 SE_DACL_PROTECTED 抹除父槽 SID。
    let mut distinct_rw: Vec<PathBuf> = Vec::with_capacity(verified_rw.len());
    for (_, _, canon) in &verified_rw {
        let covered_by_ancestor = verified_rw
            .iter()
            .any(|(_, _, other)| other != canon && canon.starts_with(other));
        if covered_by_ancestor || distinct_rw.iter().any(|d| d == canon) {
            continue;
        }
        distinct_rw.push(canon.clone());
    }

    for canon in distinct_rw {
        let has_acls = volume_supports_persistent_acls(&canon).map_err(|source| Error::Io {
            action: "检查可写沙盒目录磁盘权限能力",
            path: canon.clone(),
            source,
        })?;
        if !has_acls {
            return Err(Error::Unsupported(UnsupportedReason::FilesystemLacksAcls));
        }
        let sid = host.derive_sid(b"rw", &canon)?;
        ensure_writable_wx_slot_acl(&canon, host.user_sid(), sid.as_psid())?;
        sandbox_sids.push(sid);
    }

    host.build_restricted_token(&sandbox_sids)
}

fn canonicalize_required(path: &Path, action: &'static str) -> Result<PathBuf, Error> {
    std::fs::canonicalize(path).map_err(|source| Error::Io {
        action,
        path: path.to_path_buf(),
        source,
    })
}

fn existing_ancestor_supports_acls(path: &Path) -> io::Result<bool> {
    let abs = std::path::absolute(path)?;
    let mut cur: Option<&Path> = Some(abs.as_path());
    while let Some(p) = cur {
        if p.exists() {
            return volume_supports_persistent_acls(p);
        }
        cur = p.parent();
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "找不到任何已存在的祖先目录",
    ))
}

fn volume_supports_persistent_acls(path: &Path) -> io::Result<bool> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let raw = file.as_raw_handle();
    if is_remote_handle_or_path(raw, path) {
        return Ok(false);
    }
    let mut flags: Dword = 0;
    // SAFETY: `raw` 为存活的打开句柄，`&mut flags` 为有效栈上地址。
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            raw,
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut flags,
            ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((flags & FILE_PERSISTENT_ACLS) != 0)
}

/// 识别远程 SMB / NAS / 映射网络卷：远程服务器按网络会话凭据鉴权，不会对客户端本机受限主令牌的 `RestrictedSids` 执行双重 DACL 校验。
fn is_remote_handle_or_path(handle: RawWinHandle, path: &Path) -> bool {
    let orig_wide = path_for_security_api(path);
    if is_unc_wide_path(&orig_wide[..orig_wide.len().saturating_sub(1)])
        || is_remote_volume_path(&orig_wide)
    {
        return true;
    }

    let mut buf = vec![0u16; 512];
    let cap = buf.len() as Dword;
    // SAFETY: `handle` 为有效打开句柄，`buf` 为独占可写缓冲区。
    let mut len =
        unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), cap, VOLUME_NAME_DOS) };
    if len >= buf.len() as Dword {
        buf.resize(len as usize + 1, 0);
        let cap2 = buf.len() as Dword;
        // SAFETY: `buf` 已扩容至 `len + 1` 个 UTF-16 单元。
        len = unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), cap2, VOLUME_NAME_DOS) };
    }
    if len > 0 && (len as usize) < buf.len() {
        let final_slice = &buf[..len as usize];
        if is_unc_wide_path(final_slice) {
            return true;
        }
        let mut final_nul = final_slice.to_vec();
        final_nul.push(0);
        if is_remote_volume_path(&final_nul) {
            return true;
        }
    }
    false
}

fn is_unc_wide_path(units: &[u16]) -> bool {
    let text = String::from_utf16_lossy(units);
    let upper = text.to_ascii_uppercase();
    upper.starts_with(r"\\?\UNC\")
        || (upper.starts_with(r"\\") && !upper.starts_with(r"\\?\") && !upper.starts_with(r"\\.\"))
}

fn is_remote_volume_path(nul_terminated_path: &[u16]) -> bool {
    let cap = nul_terminated_path.len().max(260);
    let mut vol_root = vec![0u16; cap];
    let vol_cap = vol_root.len() as Dword;
    // SAFETY: `nul_terminated_path` 以 NUL 结尾，`vol_root` 容量充足且独占可写。
    let ok =
        unsafe { GetVolumePathNameW(nul_terminated_path.as_ptr(), vol_root.as_mut_ptr(), vol_cap) };
    if ok == 0 {
        return false;
    }
    // SAFETY: `GetVolumePathNameW` 成功后 `vol_root` 为合法 NUL 结尾卷根路径。
    let drive_type = unsafe { GetDriveTypeW(vol_root.as_ptr()) };
    drive_type == DRIVE_REMOTE
}

/// 使用 `InitializeAcl` + `AddAccessAllowedAceEx` 直接构造精确访问掩码与继承标志的全新 4 字节对齐 DACL，
/// 消除 `SetEntriesInAclW` 在同一主体多条不同继承域 ACE 上的覆盖或 `INHERIT_ONLY` 拆分歧义。
fn build_exact_dacl(specs: &[(Psid, Dword, Dword)]) -> Result<Vec<u32>, Error> {
    let mut total_bytes = 8usize;
    for &(sid, _, _) in specs {
        if sid.is_null() {
            return Err(Error::Setup("构造 DACL 时收到空 SID 指针".to_owned()));
        }
        // SAFETY: `sid` 非空，先校验 SID 头部合法性。
        let valid = unsafe { IsValidSid(sid) };
        if valid == 0 {
            return Err(Error::Setup("构造 DACL 时收到无效 SID".to_owned()));
        }
        // SAFETY: `sid` 已通过 `IsValidSid` 校验。
        let sid_len = unsafe { GetLengthSid(sid) } as usize;
        total_bytes = total_bytes.saturating_add(8usize.saturating_add(sid_len));
    }
    let words = total_bytes.div_ceil(4);
    let mut acl_words = vec![0u32; words];
    let acl_ptr = acl_words.as_mut_ptr().cast::<c_void>();
    let acl_bytes = (words * 4) as Dword;
    // SAFETY: `acl_words` 按 4 字节对齐且字节容量 `acl_bytes` 足以容纳 ACL 头部与全部 ACE。
    let init_ok = unsafe { InitializeAcl(acl_ptr, acl_bytes, ACL_REVISION) };
    if init_ok == 0 {
        return Err(Error::Setup(format!(
            "初始化 DACL 缓冲区失败：{}",
            io::Error::last_os_error()
        )));
    }
    for &(sid, access_mask, ace_flags) in specs {
        // SAFETY: `acl_ptr` 已初始化且剩余容量充足，`sid` 已在上方通过 `IsValidSid` 核验。
        let add_ok =
            unsafe { AddAccessAllowedAceEx(acl_ptr, ACL_REVISION, ace_flags, access_mask, sid) };
        if add_ok == 0 {
            return Err(Error::Setup(format!(
                "向 DACL 追加允许 ACE 失败：{}",
                io::Error::last_os_error()
            )));
        }
    }
    Ok(acl_words)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProtectedSubtreeMode {
    /// 强制修补整个非重解析子树（用于 `read_map_dirs` / `site_dir`，兼容 `pip install --target` 迁入的 `0o700` 包目录）。
    RepairAll,
    /// 尊重已设 `SE_DACL_PROTECTED` 且包含 `user_sid` 的子目录/子文件边界，绝不穿透宿主私密区或兄弟隔离槽。
    RespectOwnerProtected,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadonlyCheck {
    Satisfied,
    SkipOwnerProtected,
    Missing {
        has_normal: bool,
        has_restricted: bool,
    },
}

struct ReadonlyAclSpec {
    grant_generic: Dword,
    required_specific: Dword,
    inherit_flags: Dword,
    protected_mode: ProtectedSubtreeMode,
    cache_key: Option<(PathBuf, [u32; 4])>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WritableWxCheck {
    Satisfied,
    SkipOwnerProtected,
    NeedsRepair,
}

struct ReadonlyAclSids<'a> {
    user_sid: Psid,
    sandbox_sid: Psid,
    normal_ok: [Psid; 3],
    restricted_ok: [Psid; 3],
    deny_relevant: [Psid; 11],
    _keep_alive: &'a [LocalSid],
}

struct ReadonlyAclQuery<'a> {
    user_sid: Psid,
    normal_acceptable: &'a [Psid],
    restricted_acceptable: &'a [Psid],
    deny_relevant: &'a [Psid],
    required_specific: Dword,
}

#[derive(Clone, Copy)]
struct WritableWxSids {
    user_sid: Psid,
    sys_sid: Psid,
    adm_sid: Psid,
    slot_sid: Psid,
    low_il_sid: Psid,
}

/// 确保只读/可执行路径（单文件或目录及其全部非重解析后代）同时满足受限令牌的 `NormalSids` 与 `RestrictedSids` 双重 DACL 校验：
/// - 按「当前对象自身」「子文件继承」「子目录继承」三维累计有效允许掩码，并忽略无关主体（如 `Guest`）的拒绝项，已满足时 0 次写跳过；
/// - 否则按需仅为缺失侧补充 ACE（`NormalSids` 缺失时授予宿主 `GENERIC_ALL` 保留完整控制权；`RestrictedSids` 缺失时授予 `sandbox_sid` 最小只读/执行 `grant_generic`）；
/// - 若目标为目录，继续遍历子树核验非重解析子目录与子文件：在 `RepairAll` 下修补由 `pip` 等 `mkdtemp(0o700)` 迁入的 `SE_DACL_PROTECTED` 子项；在 `RespectOwnerProtected` 下跳过带 `SE_DACL_PROTECTED` 且含 `user_sid` 的宿主私有/隔离槽边界。
fn ensure_readonly_acl(
    path: &Path,
    user_sid: Psid,
    logon_sid: Psid,
    sandbox_sid: Psid,
    spec: ReadonlyAclSpec,
) -> Result<(), Error> {
    let local_sids = [
        LocalSid::from_string("S-1-1-0")?,
        LocalSid::from_string("S-1-5-32-545")?,
        LocalSid::from_string("S-1-5-12")?,
        LocalSid::from_string("S-1-5-11")?,
        LocalSid::from_string("S-1-5-4")?,
        LocalSid::from_string("S-1-2-1")?,
        LocalSid::from_string("S-1-2-0")?,
        LocalSid::from_string("S-1-5-113")?,
    ];
    let sid_everyone = local_sids[0].as_psid();
    let sid_users = local_sids[1].as_psid();
    let sid_restricted = local_sids[2].as_psid();
    let sid_authenticated = local_sids[3].as_psid();
    let sid_interactive = local_sids[4].as_psid();
    let sid_console = local_sids[5].as_psid();
    let sid_local = local_sids[6].as_psid();
    let sid_local_acct = local_sids[7].as_psid();

    let sids = ReadonlyAclSids {
        user_sid,
        sandbox_sid,
        normal_ok: [user_sid, sid_users, sid_everyone],
        restricted_ok: [sandbox_sid, sid_users, sid_everyone],
        deny_relevant: [
            user_sid,
            logon_sid,
            sandbox_sid,
            sid_everyone,
            sid_users,
            sid_restricted,
            sid_authenticated,
            sid_interactive,
            sid_console,
            sid_local,
            sid_local_acct,
        ],
        _keep_alive: &local_sids,
    };

    let root_outcome = ensure_readonly_acl_entry(path, &sids, &spec, false)?;
    if spec.inherit_flags == INHERIT_NONE {
        return Ok(());
    }
    if !root_outcome.mutated
        && let Some(ref key) = spec.cache_key
    {
        let cache = VERIFIED_EXEC_TREES.get_or_init(|| Mutex::new(HashSet::new()));
        let guard = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.contains(key) {
            return Ok(());
        }
    }

    let respect_owner = spec.protected_mode == ProtectedSubtreeMode::RespectOwnerProtected;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|source| Error::Io {
            action: "扫描只读沙盒目录子项",
            path: dir.clone(),
            source,
        })?;
        for entry_res in entries {
            let entry = entry_res.map_err(|source| Error::Io {
                action: "读取只读沙盒目录条目",
                path: dir.clone(),
                source,
            })?;
            let child = entry.path();
            let meta = std::fs::symlink_metadata(&child).map_err(|source| Error::Io {
                action: "读取只读沙盒条目元数据",
                path: child.clone(),
                source,
            })?;
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                continue;
            }
            let child_is_dir = meta.is_dir();
            let child_spec = ReadonlyAclSpec {
                grant_generic: spec.grant_generic,
                required_specific: spec.required_specific,
                inherit_flags: if child_is_dir {
                    spec.inherit_flags
                } else {
                    INHERIT_NONE
                },
                protected_mode: spec.protected_mode,
                cache_key: None,
            };
            let outcome = ensure_readonly_acl_entry(&child, &sids, &child_spec, respect_owner)?;
            if child_is_dir && outcome.should_descend {
                stack.push(child);
            }
        }
    }
    if let Some(key) = spec.cache_key {
        let cache = VERIFIED_EXEC_TREES.get_or_init(|| Mutex::new(HashSet::new()));
        let mut guard = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= 256 {
            guard.clear();
        }
        guard.insert(key);
    }
    Ok(())
}

struct ReadonlyEntryOutcome {
    should_descend: bool,
    mutated: bool,
}

/// 返回 `should_descend = true` 表示可继续遍历其子树（非受保护的宿主私有或隔离槽边界），`false` 表示跳过该分支。
fn ensure_readonly_acl_entry(
    path: &Path,
    sids: &ReadonlyAclSids<'_>,
    spec: &ReadonlyAclSpec,
    respect_owner_protected: bool,
) -> Result<ReadonlyEntryOutcome, Error> {
    let is_dir = spec.inherit_flags != INHERIT_NONE;
    let query = ReadonlyAclQuery {
        user_sid: sids.user_sid,
        normal_acceptable: &sids.normal_ok,
        restricted_acceptable: &sids.restricted_ok,
        deny_relevant: &sids.deny_relevant,
        required_specific: spec.required_specific,
    };
    match check_readonly_acl_state(path, &query, is_dir, respect_owner_protected) {
        ReadonlyCheck::Satisfied => {
            return Ok(ReadonlyEntryOutcome {
                should_descend: true,
                mutated: false,
            });
        }
        ReadonlyCheck::SkipOwnerProtected => {
            return Ok(ReadonlyEntryOutcome {
                should_descend: false,
                mutated: false,
            });
        }
        ReadonlyCheck::Missing { .. } => {}
    }

    let _guard = ACL_MUTATION_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (has_normal, has_restricted) =
        match check_readonly_acl_state(path, &query, is_dir, respect_owner_protected) {
            ReadonlyCheck::Satisfied => {
                return Ok(ReadonlyEntryOutcome {
                    should_descend: true,
                    mutated: false,
                });
            }
            ReadonlyCheck::SkipOwnerProtected => {
                return Ok(ReadonlyEntryOutcome {
                    should_descend: false,
                    mutated: false,
                });
            }
            ReadonlyCheck::Missing {
                has_normal,
                has_restricted,
            } => (has_normal, has_restricted),
        };

    if is_dir && spec.protected_mode == ProtectedSubtreeMode::RepairAll {
        // `RepairAll` 目录（如 `site_dir`）进入慢路径传播可继承 ACE 前，先核验整棵子树不含 NTFS Junction / 符号链接。
        crate::file_verify::verify_dir_tree_no_reparse(path).map_err(|err| Error::InvalidPath {
            path: path.to_path_buf(),
            reason: err.to_string(),
        })?;
    }

    let mut wpath = path_for_security_api(path);
    let mut old_dacl: Pacl = ptr::null_mut();
    let mut sd_raw: PSecurityDescriptor = ptr::null_mut();
    // SAFETY: `wpath` 为有效 NUL 结尾路径，成功时返回的 `sd_raw` 由 `LocalFree` 释放。
    let rc = unsafe {
        GetNamedSecurityInfoW(
            wpath.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut old_dacl,
            ptr::null_mut(),
            &mut sd_raw,
        )
    };
    if rc != 0 {
        return Err(Error::Setup(format!(
            "读取只读沙盒路径 {} 的 DACL 失败：Win32 错误 {rc}",
            path.display()
        )));
    }
    let _sd_guard = LocalAllocGuard(sd_raw);

    let mut entries = Vec::with_capacity(2);
    if !has_normal {
        entries.push(make_explicit_access(
            sids.user_sid,
            GENERIC_ALL,
            spec.inherit_flags,
        ));
    }
    if !has_restricted {
        entries.push(make_explicit_access(
            sids.sandbox_sid,
            spec.grant_generic,
            spec.inherit_flags,
        ));
    }
    let mut new_dacl_raw: Pacl = ptr::null_mut();
    // SAFETY: `entries` 与 `old_dacl` 在 `_sd_guard` 存活期间有效，成功生成的 `new_dacl_raw` 由 `LocalFree` 释放。
    let rc2 = unsafe {
        SetEntriesInAclW(
            entries.len() as Dword,
            entries.as_ptr(),
            old_dacl,
            &mut new_dacl_raw,
        )
    };
    if rc2 != 0 {
        return Err(Error::Setup(format!(
            "构建只读沙盒路径 {} 的 DACL 失败：Win32 错误 {rc2}",
            path.display()
        )));
    }
    let _acl_guard = LocalAllocGuard(new_dacl_raw);

    // SAFETY: `wpath` 可写且以 NUL 结尾，`new_dacl_raw` 为有效 ACL，不覆盖文件原有的继承标志。
    let rc3 = unsafe {
        SetNamedSecurityInfoW(
            wpath.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            new_dacl_raw,
            ptr::null_mut(),
        )
    };
    if rc3 != 0 {
        return Err(Error::Setup(format!(
            "写入只读沙盒路径 {} 的 DACL 失败：Win32 错误 {rc3}",
            path.display()
        )));
    }
    Ok(ReadonlyEntryOutcome {
        should_descend: true,
        mutated: true,
    })
}

/// 确保可写槽目录及其非私有后代具备受保护 W^X DACL（仅 `SYSTEM`、`Administrators`、当前 `user_sid` 完全控制，加唯一 `slot_sid` 的 W^X 无执行读写与仅容器遍历位）及 `Low Mandatory Level` 标签；
/// 对已设 `SE_DACL_PROTECTED` 且包含 `user_sid` 的独立子槽边界（如 `extra_rw_dirs` `<cache>/staging/task-<id>`）保留其自身专属 `slot_sid`，绝不覆盖。
fn ensure_writable_wx_slot_acl(path: &Path, user_sid: Psid, slot_sid: Psid) -> Result<(), Error> {
    let sid_system = LocalSid::from_string("S-1-5-18")?;
    let sid_admins = LocalSid::from_string("S-1-5-32-544")?;
    let low_il = LocalSid::from_string("S-1-16-4096")?;
    let wx_sids = WritableWxSids {
        user_sid,
        sys_sid: sid_system.as_psid(),
        adm_sid: sid_admins.as_psid(),
        slot_sid,
        low_il_sid: low_il.as_psid(),
    };

    let _ = ensure_writable_wx_acl_entry(path, &wx_sids, true, true)?;

    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|source| Error::Io {
            action: "扫描可写沙盒目录子项",
            path: dir.clone(),
            source,
        })?;
        for entry_res in entries {
            let entry = entry_res.map_err(|source| Error::Io {
                action: "读取可写沙盒目录条目",
                path: dir.clone(),
                source,
            })?;
            let child = entry.path();
            let meta = std::fs::symlink_metadata(&child).map_err(|source| Error::Io {
                action: "读取可写沙盒条目元数据",
                path: child.clone(),
                source,
            })?;
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                return Err(Error::InvalidPath {
                    path: child,
                    reason: "可写沙盒目录子树包含符号链接或重解析点".to_owned(),
                });
            }
            let child_is_dir = meta.is_dir();
            let should_descend =
                ensure_writable_wx_acl_entry(&child, &wx_sids, child_is_dir, false)?;
            if child_is_dir && should_descend {
                stack.push(child);
            }
        }
    }
    Ok(())
}

fn ensure_writable_wx_acl_entry(
    path: &Path,
    sids: &WritableWxSids,
    is_dir: bool,
    is_slot_root: bool,
) -> Result<bool, Error> {
    match check_writable_wx_acl_state(path, sids, is_dir, is_slot_root) {
        WritableWxCheck::Satisfied => return Ok(true),
        WritableWxCheck::SkipOwnerProtected => return Ok(false),
        WritableWxCheck::NeedsRepair => {}
    }

    let _guard = ACL_MUTATION_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match check_writable_wx_acl_state(path, sids, is_dir, is_slot_root) {
        WritableWxCheck::Satisfied => return Ok(true),
        WritableWxCheck::SkipOwnerProtected => return Ok(false),
        WritableWxCheck::NeedsRepair => {}
    }

    if is_dir {
        // 慢路径调用 `SetNamedSecurityInfoW` 向已有子项传播可继承 ACE 与低完整性标签前，
        // 对任何目录（含槽根与需要修补的子目录）深度扫描确认子树不含任何 NTFS Junction 或符号链接，阻断借继承传播穿透受害者目录。
        crate::file_verify::verify_dir_tree_no_reparse(path).map_err(|err| Error::InvalidPath {
            path: path.to_path_buf(),
            reason: err.to_string(),
        })?;
    }

    let mut acl_words = if is_slot_root {
        build_exact_dacl(&[
            (sids.sys_sid, FILE_ALL_ACCESS, INHERIT_OI_CI),
            (sids.adm_sid, FILE_ALL_ACCESS, INHERIT_OI_CI),
            (sids.user_sid, FILE_ALL_ACCESS, INHERIT_OI_CI),
            (sids.slot_sid, RW_NO_EXEC_MASK, INHERIT_OI_CI),
            (sids.slot_sid, FILE_TRAVERSE, INHERIT_CI_ONLY),
        ])?
    } else {
        // 槽内被异常迁入的 `SE_DACL_PROTECTED` 子目录/子文件清空显式保护并恢复向槽根继承，确保后续 `commit_ephemeral_account` 转正换槽后可平滑迁移到新 SID。
        build_exact_dacl(&[])?
    };
    let new_dacl_raw: Pacl = acl_words.as_mut_ptr().cast::<c_void>();
    let dacl_info = if is_slot_root {
        DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION
    } else {
        DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION
    };

    let mut wpath = path_for_security_api(path);
    // SAFETY: 槽根写入受保护精确 DACL，槽内异常子项清除保护并恢复向槽根 W^X DACL 继承。
    let rc2 = unsafe {
        SetNamedSecurityInfoW(
            wpath.as_mut_ptr(),
            SE_FILE_OBJECT,
            dacl_info,
            ptr::null_mut(),
            ptr::null_mut(),
            new_dacl_raw,
            ptr::null_mut(),
        )
    };
    if rc2 != 0 {
        return Err(Error::Setup(format!(
            "写入可写沙盒路径 {} 的 DACL 失败：Win32 错误 {rc2}",
            path.display()
        )));
    }

    let sddl_str = if is_dir {
        "S:(ML;OICI;NW;;;LW)"
    } else {
        "S:(ML;;NW;;;LW)"
    };
    let label_sddl = to_wide_nul(OsStr::new(sddl_str));
    let mut label_sd: PSecurityDescriptor = ptr::null_mut();
    // SAFETY: `label_sddl` 为常量 SDDL 字符串，生成的安全描述符由 `LocalFree` 释放。
    let sd_ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            label_sddl.as_ptr(),
            1,
            &mut label_sd,
            ptr::null_mut(),
        )
    };
    if sd_ok == 0 || label_sd.is_null() {
        return Err(Error::Setup(format!(
            "解析低完整性级别 SDDL 失败：{}",
            io::Error::last_os_error()
        )));
    }
    let _label_guard = LocalAllocGuard(label_sd);
    let mut sacl_present: WinBool = 0;
    let mut sacl: Pacl = ptr::null_mut();
    let mut sacl_defaulted: WinBool = 0;
    // SAFETY: `label_sd` 有效，提取其中的完整性标签 SACL 指针（生命周期绑定于 `_label_guard`）。
    let got_sacl = unsafe {
        GetSecurityDescriptorSacl(label_sd, &mut sacl_present, &mut sacl, &mut sacl_defaulted)
    };
    if got_sacl == 0 || sacl_present == 0 || sacl.is_null() {
        return Err(Error::Setup("提取低完整性级别 SACL 失败".to_owned()));
    }

    // SAFETY: 对可写沙盒路径设置 `Low Mandatory Level` 标签。
    let rc3 = unsafe {
        SetNamedSecurityInfoW(
            wpath.as_mut_ptr(),
            SE_FILE_OBJECT,
            LABEL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            sacl,
        )
    };
    if rc3 != 0 {
        return Err(Error::Setup(format!(
            "写入可写沙盒路径 {} 的低完整性标签失败：Win32 错误 {rc3}",
            path.display()
        )));
    }
    Ok(true)
}

fn ensure_owner_only_protected_acl(path: &Path, user_sid: Psid) -> Result<(), Error> {
    let sid_system = LocalSid::from_string("S-1-5-18")?;
    let sid_admins = LocalSid::from_string("S-1-5-32-544")?;
    let is_dir = path.is_dir();

    if check_owner_only_acl_fast(
        path,
        user_sid,
        sid_system.as_psid(),
        sid_admins.as_psid(),
        is_dir,
    ) {
        return Ok(());
    }

    let _guard = ACL_MUTATION_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if check_owner_only_acl_fast(
        path,
        user_sid,
        sid_system.as_psid(),
        sid_admins.as_psid(),
        is_dir,
    ) {
        return Ok(());
    }

    let inherit = if is_dir { INHERIT_OI_CI } else { INHERIT_NONE };
    let mut acl_words = build_exact_dacl(&[
        (sid_system.as_psid(), FILE_ALL_ACCESS, inherit),
        (sid_admins.as_psid(), FILE_ALL_ACCESS, inherit),
        (user_sid, FILE_ALL_ACCESS, inherit),
    ])?;
    let new_dacl_raw: Pacl = acl_words.as_mut_ptr().cast::<c_void>();

    let mut wpath = path_for_security_api(path);
    // SAFETY: 写入受保护私有 DACL，防止父目录继承泄露宿主私有文件。
    let rc2 = unsafe {
        SetNamedSecurityInfoW(
            wpath.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            new_dacl_raw,
            ptr::null_mut(),
        )
    };
    if rc2 != 0 {
        return Err(Error::Setup(format!(
            "收紧私有路径 {} 的 DACL 失败：Win32 错误 {rc2}",
            path.display()
        )));
    }
    Ok(())
}

/// 按「当前对象自身（非 `INHERIT_ONLY_ACE`）」「子文件递归继承」「子目录递归继承」三维累计一组主体的允许掩码。
fn accumulate_allowed_masks(aces: &[ParsedAce], acceptable_sids: &[Psid]) -> (Dword, Dword, Dword) {
    let mut self_mask: Dword = 0;
    let mut file_inh: Dword = 0;
    let mut dir_inh: Dword = 0;
    for ace in aces {
        if ace.ace_type != ACCESS_ALLOWED_ACE_TYPE || ace.sid.is_null() {
            continue;
        }
        if !acceptable_sids
            .iter()
            .any(|&s| !s.is_null() && sids_equal(ace.sid, s))
        {
            continue;
        }
        let expanded = expand_file_generic_mask(ace.mask);
        if (ace.ace_flags & INHERIT_ONLY_ACE) == 0 {
            self_mask |= expanded;
        }
        if (ace.ace_flags & NO_PROPAGATE_INHERIT_ACE) == 0 {
            if (ace.ace_flags & OBJECT_INHERIT_ACE) != 0 {
                file_inh |= expanded;
            }
            if (ace.ace_flags & CONTAINER_INHERIT_ACE) != 0 {
                dir_inh |= expanded;
            }
        }
    }
    (self_mask, file_inh, dir_inh)
}

fn aces_contain_self_allow(aces: &[ParsedAce], sid: Psid) -> bool {
    aces.iter().any(|ace| {
        ace.ace_type == ACCESS_ALLOWED_ACE_TYPE
            && (ace.ace_flags & INHERIT_ONLY_ACE) == 0
            && !ace.sid.is_null()
            && sids_equal(ace.sid, sid)
    })
}

#[cfg(test)]
fn check_readonly_acl_fast(
    path: &Path,
    normal_acceptable: &[Psid],
    restricted_acceptable: &[Psid],
    deny_relevant: &[Psid],
    required_specific: Dword,
    is_dir: bool,
) -> (bool, bool) {
    let query = ReadonlyAclQuery {
        user_sid: ptr::null_mut(),
        normal_acceptable,
        restricted_acceptable,
        deny_relevant,
        required_specific,
    };
    match check_readonly_acl_state(path, &query, is_dir, false) {
        ReadonlyCheck::Satisfied | ReadonlyCheck::SkipOwnerProtected => (true, true),
        ReadonlyCheck::Missing {
            has_normal,
            has_restricted,
        } => (has_normal, has_restricted),
    }
}

fn check_readonly_acl_state(
    path: &Path,
    query: &ReadonlyAclQuery<'_>,
    is_dir: bool,
    respect_owner_protected: bool,
) -> ReadonlyCheck {
    let wpath = path_for_security_api(path);
    let mut dacl: Pacl = ptr::null_mut();
    let mut sd_raw: PSecurityDescriptor = ptr::null_mut();
    // SAFETY: 只读读取路径 DACL。
    let rc = unsafe {
        GetNamedSecurityInfoW(
            wpath.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut sd_raw,
        )
    };
    if rc != 0 {
        return ReadonlyCheck::Missing {
            has_normal: false,
            has_restricted: false,
        };
    }
    let _sd_guard = LocalAllocGuard(sd_raw);
    if dacl.is_null() {
        return ReadonlyCheck::Satisfied;
    }

    let Some(aces) = inspect_acl_aces(dacl) else {
        return ReadonlyCheck::Missing {
            has_normal: false,
            has_restricted: false,
        };
    };
    if respect_owner_protected
        && !query.user_sid.is_null()
        && is_dacl_protected(sd_raw)
        && aces_contain_self_allow(&aces, query.user_sid)
    {
        return ReadonlyCheck::SkipOwnerProtected;
    }
    for ace in &aces {
        if ace.ace_type != ACCESS_DENIED_ACE_TYPE {
            continue;
        }
        if ace.sid.is_null() {
            return ReadonlyCheck::Missing {
                has_normal: false,
                has_restricted: false,
            };
        }
        let scope_applies = (ace.ace_flags & INHERIT_ONLY_ACE) == 0 || is_dir;
        if scope_applies
            && (expand_file_generic_mask(ace.mask) & query.required_specific) != 0
            && query
                .deny_relevant
                .iter()
                .any(|&s| !s.is_null() && sids_equal(ace.sid, s))
        {
            return ReadonlyCheck::Missing {
                has_normal: false,
                has_restricted: false,
            };
        }
    }

    let satisfies = |sids: &[Psid]| {
        let (self_m, file_m, dir_m) = accumulate_allowed_masks(&aces, sids);
        let self_ok = (self_m & query.required_specific) == query.required_specific;
        let inh_ok = !is_dir
            || ((file_m & query.required_specific) == query.required_specific
                && (dir_m & query.required_specific) == query.required_specific);
        self_ok && inh_ok
    };
    let has_normal = satisfies(query.normal_acceptable);
    let has_restricted = satisfies(query.restricted_acceptable);
    if has_normal && has_restricted {
        ReadonlyCheck::Satisfied
    } else {
        ReadonlyCheck::Missing {
            has_normal,
            has_restricted,
        }
    }
}

#[cfg(test)]
fn check_writable_wx_acl_fast(
    path: &Path,
    sids: &WritableWxSids,
    is_dir: bool,
    require_protected: bool,
) -> bool {
    check_writable_wx_acl_state(path, sids, is_dir, require_protected) == WritableWxCheck::Satisfied
}

fn check_writable_wx_acl_state(
    path: &Path,
    sids: &WritableWxSids,
    is_dir: bool,
    is_slot_root: bool,
) -> WritableWxCheck {
    let wpath = path_for_security_api(path);
    let mut dacl: Pacl = ptr::null_mut();
    let mut sacl: Pacl = ptr::null_mut();
    let mut sd_raw: PSecurityDescriptor = ptr::null_mut();
    // SAFETY: 只读查询路径 DACL 与完整性标签 SACL。
    let rc = unsafe {
        GetNamedSecurityInfoW(
            wpath.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut dacl,
            &mut sacl,
            &mut sd_raw,
        )
    };
    if rc != 0 || dacl.is_null() {
        return WritableWxCheck::NeedsRepair;
    }
    let _sd_guard = LocalAllocGuard(sd_raw);

    let dacl_protected = is_dacl_protected(sd_raw);
    if is_slot_root && !dacl_protected {
        return WritableWxCheck::NeedsRepair;
    }

    let Some(aces) = inspect_acl_aces(dacl) else {
        return WritableWxCheck::NeedsRepair;
    };
    let owner_protected_fallback = || {
        if !is_slot_root && dacl_protected && aces_contain_self_allow(&aces, sids.user_sid) {
            WritableWxCheck::SkipOwnerProtected
        } else {
            WritableWxCheck::NeedsRepair
        }
    };
    let allowed_owners = [sids.user_sid, sids.sys_sid, sids.adm_sid];

    for ace in &aces {
        if ace.ace_type != ACCESS_ALLOWED_ACE_TYPE || ace.sid.is_null() {
            return owner_protected_fallback();
        }
        let expanded = expand_file_generic_mask(ace.mask);
        if sids_equal(ace.sid, sids.slot_sid) {
            // 任何对文件或可继承子文件生效的 slot_sid ACE 严禁携带 FILE_EXECUTE
            let applies_to_file = !is_dir || (ace.ace_flags & OBJECT_INHERIT_ACE) != 0;
            if applies_to_file && (expanded & FILE_EXECUTE) != 0 {
                return owner_protected_fallback();
            }
        } else if !allowed_owners.iter().any(|&s| sids_equal(ace.sid, s)) {
            // 存在其他陌生 SID（如旧槽 SID、OWNER RIGHTS 或 BUILTIN\Users），需重写清理
            return owner_protected_fallback();
        }
    }

    let (u_self, u_file, u_dir) = accumulate_allowed_masks(&aces, &[sids.user_sid]);
    if (u_self & RW_NO_EXEC_MASK) != RW_NO_EXEC_MASK {
        return owner_protected_fallback();
    }
    if is_dir
        && ((u_file & RW_NO_EXEC_MASK) != RW_NO_EXEC_MASK
            || (u_dir & RW_NO_EXEC_MASK) != RW_NO_EXEC_MASK)
    {
        return owner_protected_fallback();
    }

    let (s_self, s_file, s_dir) = accumulate_allowed_masks(&aces, &[sids.slot_sid]);
    if is_dir {
        let req_dir_mask = RW_NO_EXEC_MASK | FILE_TRAVERSE;
        if (s_self & req_dir_mask) != req_dir_mask
            || (s_file & RW_NO_EXEC_MASK) != RW_NO_EXEC_MASK
            || (s_file & FILE_EXECUTE) != 0
            || (s_dir & req_dir_mask) != req_dir_mask
        {
            return owner_protected_fallback();
        }
    } else if (s_self & RW_NO_EXEC_MASK) != RW_NO_EXEC_MASK || (s_self & FILE_EXECUTE) != 0 {
        return owner_protected_fallback();
    }

    if sacl.is_null() {
        return owner_protected_fallback();
    }
    let Some(sacl_aces) = inspect_acl_aces(sacl) else {
        return owner_protected_fallback();
    };
    let req_inh = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
    let has_low_il = sacl_aces.iter().any(|a| {
        a.ace_type == SYSTEM_MANDATORY_LABEL_ACE_TYPE
            && (a.ace_flags & INHERIT_ONLY_ACE) == 0
            && (a.ace_flags & NO_PROPAGATE_INHERIT_ACE) == 0
            && (!is_dir || (a.ace_flags & req_inh) == req_inh)
            && sids_equal(a.sid, sids.low_il_sid)
    });
    if has_low_il {
        WritableWxCheck::Satisfied
    } else {
        owner_protected_fallback()
    }
}

fn check_owner_only_acl_fast(
    path: &Path,
    user_sid: Psid,
    sys_sid: Psid,
    adm_sid: Psid,
    is_dir: bool,
) -> bool {
    let wpath = path_for_security_api(path);
    let mut dacl: Pacl = ptr::null_mut();
    let mut sd_raw: PSecurityDescriptor = ptr::null_mut();
    // SAFETY: 只读查询路径顶层 DACL。
    let rc = unsafe {
        GetNamedSecurityInfoW(
            wpath.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut sd_raw,
        )
    };
    if rc != 0 || dacl.is_null() {
        return false;
    }
    let _sd_guard = LocalAllocGuard(sd_raw);
    if !is_dacl_protected(sd_raw) {
        return false;
    }
    let Some(aces) = inspect_acl_aces(dacl) else {
        return false;
    };
    let allowed = [user_sid, sys_sid, adm_sid];
    for ace in &aces {
        if ace.ace_type != ACCESS_ALLOWED_ACE_TYPE || ace.sid.is_null() {
            return false;
        }
        if !allowed.iter().any(|&s| sids_equal(ace.sid, s)) {
            return false;
        }
    }
    let (u_self, u_file, u_dir) = accumulate_allowed_masks(&aces, &[user_sid]);
    if (u_self & RW_NO_EXEC_MASK) != RW_NO_EXEC_MASK {
        return false;
    }
    !is_dir
        || ((u_file & RW_NO_EXEC_MASK) == RW_NO_EXEC_MASK
            && (u_dir & RW_NO_EXEC_MASK) == RW_NO_EXEC_MASK)
}

fn is_dacl_protected(sd: PSecurityDescriptor) -> bool {
    let mut control: Word = 0;
    let mut rev: Dword = 0;
    // SAFETY: `sd` 为 `GetNamedSecurityInfoW` 返回的有效安全描述符。
    let ok = unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut rev) };
    ok != 0 && (control & SE_DACL_PROTECTED) != 0
}

struct ParsedAce {
    ace_type: u8,
    ace_flags: u8,
    mask: Dword,
    sid: Psid,
}

fn inspect_acl_aces(acl: Pacl) -> Option<Vec<ParsedAce>> {
    let mut size_info = AclSizeInformation::default();
    let info_ptr = (&raw mut size_info).cast::<c_void>();
    let info_len = core::mem::size_of::<AclSizeInformation>() as Dword;
    // SAFETY: `acl` 为有效非空 ACL 指针，`AclSizeInformation` 对应信息类 `2`。
    let ok = unsafe { GetAclInformation(acl, info_ptr, info_len, 2) };
    if ok == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(size_info.ace_count as usize);
    for idx in 0..size_info.ace_count {
        let mut raw_ace: *mut c_void = ptr::null_mut();
        // SAFETY: `idx < size_info.ace_count`，返回的 `raw_ace` 指向 `acl` 内部条目。
        let got = unsafe { GetAce(acl, idx, &mut raw_ace) };
        if got == 0 || raw_ace.is_null() {
            return None;
        }
        let hdr_ptr = raw_ace.cast::<AceHeader>();
        // SAFETY: 所有 Win32 ACE 均以 `ACE_HEADER` 起始。
        let ace_type = unsafe { (*hdr_ptr).ace_type };
        // SAFETY: 同上读取 `ace_flags`。
        let ace_flags = unsafe { (*hdr_ptr).ace_flags };
        // SAFETY: 同上读取 `ace_size`。
        let ace_size = unsafe { (*hdr_ptr).ace_size } as usize;
        if (ace_type == ACCESS_ALLOWED_ACE_TYPE
            || ace_type == ACCESS_DENIED_ACE_TYPE
            || ace_type == SYSTEM_MANDATORY_LABEL_ACE_TYPE)
            && ace_size >= core::mem::size_of::<AccessAllowedAceHeader>()
        {
            let full_ptr = raw_ace.cast::<AccessAllowedAceHeader>();
            // SAFETY: 上方已核对 `ace_type` 为标准掩码+SID 布局且 `ace_size` 足够容纳头部。
            let mask = unsafe { (*full_ptr).mask };
            // SAFETY: `sid_start` 字段地址即为内嵌 SID 的起始位置。
            let sid = unsafe { (&raw mut (*full_ptr).sid_start).cast::<c_void>() };
            out.push(ParsedAce {
                ace_type,
                ace_flags,
                mask,
                sid,
            });
        } else {
            out.push(ParsedAce {
                ace_type,
                ace_flags,
                mask: 0,
                sid: ptr::null_mut(),
            });
        }
    }
    Some(out)
}

fn make_explicit_access(sid: Psid, perms: Dword, inheritance: Dword) -> ExplicitAccessW {
    ExplicitAccessW {
        grf_access_permissions: perms,
        grf_access_mode: SET_ACCESS,
        grf_inheritance: inheritance,
        trustee: TrusteeW {
            multiple_trustee: ptr::null_mut(),
            multiple_trustee_operation: 0,
            trustee_form: TRUSTEE_IS_SID,
            trustee_type: 0,
            ptstr_name: sid.cast::<u16>(),
        },
    }
}

fn query_token_info(
    token: RawWinHandle,
    class: u32,
    label: &'static str,
) -> Result<Vec<u8>, Error> {
    let mut needed: Dword = 0;
    // SAFETY: 传入空缓冲区查询 `GetTokenInformation` 所需的精确字节长度。
    let _ = unsafe { GetTokenInformation(token, class, ptr::null_mut(), 0, &mut needed) };
    if needed == 0 {
        return Err(Error::Setup(format!(
            "查询 {label} 长度失败：{}",
            io::Error::last_os_error()
        )));
    }
    let mut buf = vec![0u8; needed as usize];
    let buf_ptr = buf.as_mut_ptr().cast::<c_void>();
    // SAFETY: `buf` 容量精确为 `needed` 字节，独占可写。
    let ok = unsafe { GetTokenInformation(token, class, buf_ptr, needed, &mut needed) };
    if ok == 0 {
        return Err(Error::Setup(format!(
            "读取 {label} 失败：{}",
            io::Error::last_os_error()
        )));
    }
    Ok(buf)
}

fn parse_token_groups(buf: &[u8]) -> Result<&[SidAndAttributes], Error> {
    let align_offset = core::mem::align_of::<SidAndAttributes>().max(core::mem::size_of::<Dword>());
    if buf.len() < align_offset {
        return Err(Error::Setup("TokenGroups 缓冲区过短".to_owned()));
    }
    let count_ptr = buf.as_ptr().cast::<Dword>();
    // SAFETY: `buf` 至少包含首部 `GroupCount: Dword`。
    let count = unsafe { *count_ptr } as usize;
    let needed =
        align_offset.saturating_add(count.saturating_mul(core::mem::size_of::<SidAndAttributes>()));
    if buf.len() < needed {
        return Err(Error::Setup("TokenGroups 数组越界".to_owned()));
    }
    // SAFETY: `align_offset <= buf.len()`，偏移仍在同一分配块内。
    let base = unsafe { buf.as_ptr().add(align_offset) };
    let arr_ptr = base.cast::<SidAndAttributes>();
    // SAFETY: `arr_ptr` 对齐且长度 `count` 已在上方核对不超过 `buf.len()`。
    let slice = unsafe { core::slice::from_raw_parts(arr_ptr, count) };
    Ok(slice)
}

fn parse_token_privileges(buf: &[u8]) -> Result<&[LuidAndAttributes], Error> {
    let offset = core::mem::size_of::<Dword>();
    if buf.len() < offset {
        return Err(Error::Setup("TokenPrivileges 缓冲区过短".to_owned()));
    }
    let count_ptr = buf.as_ptr().cast::<Dword>();
    // SAFETY: `buf` 至少包含首部 `PrivilegeCount: Dword`。
    let count = unsafe { *count_ptr } as usize;
    let needed =
        offset.saturating_add(count.saturating_mul(core::mem::size_of::<LuidAndAttributes>()));
    if buf.len() < needed {
        return Err(Error::Setup("TokenPrivileges 数组越界".to_owned()));
    }
    // SAFETY: `offset <= buf.len()`，偏移在同一分配块内。
    let base = unsafe { buf.as_ptr().add(offset) };
    let arr_ptr = base.cast::<LuidAndAttributes>();
    // SAFETY: `LuidAndAttributes` 为 4 字节对齐且总长度已核对在 `buf` 范围内。
    let slice = unsafe { core::slice::from_raw_parts(arr_ptr, count) };
    Ok(slice)
}

fn inspect_sid_bytes(sid: Psid) -> Result<(Vec<u8>, Option<MachineSidPrefix>), Error> {
    if sid.is_null() {
        return Err(Error::Setup("收到空 SID 指针".to_owned()));
    }
    // SAFETY: `sid` 来自内核返回的 `TokenUser`。
    let valid = unsafe { IsValidSid(sid) };
    if valid == 0 {
        return Err(Error::Setup("当前用户 SID 无效".to_owned()));
    }
    // SAFETY: `sid` 已通过 `IsValidSid` 校验。
    let len = unsafe { GetLengthSid(sid) } as usize;
    let byte_ptr = sid.cast::<u8>();
    // SAFETY: `sid` 连续可读字节长度为 `len`。
    let raw_bytes = unsafe { core::slice::from_raw_parts(byte_ptr, len) }.to_vec();

    // SAFETY: `sid` 已通过 `IsValidSid` 校验。
    let auth_ptr = unsafe { GetSidIdentifierAuthority(sid) };
    // SAFETY: `sid` 已通过 `IsValidSid` 校验。
    let count_ptr = unsafe { GetSidSubAuthorityCount(sid) };
    let mut machine_prefix = None;
    if !auth_ptr.is_null() && !count_ptr.is_null() {
        // SAFETY: `auth_ptr` 非空且指向 `sid` 内的 6 字节权威结构。
        let auth = unsafe { (*auth_ptr).value };
        // SAFETY: `count_ptr` 非空且指向子权威个数。
        let count = unsafe { *count_ptr };
        if auth == [0, 0, 0, 0, 0, 5] && count >= 4 {
            // SAFETY: `count >= 4`，索引 0..=3 均合法。
            let p0 = unsafe { GetSidSubAuthority(sid, 0) };
            // SAFETY: 索引 1 合法。
            let p1 = unsafe { GetSidSubAuthority(sid, 1) };
            // SAFETY: 索引 2 合法。
            let p2 = unsafe { GetSidSubAuthority(sid, 2) };
            // SAFETY: 索引 3 合法。
            let p3 = unsafe { GetSidSubAuthority(sid, 3) };
            if !p0.is_null() && !p1.is_null() && !p2.is_null() && !p3.is_null() {
                // SAFETY: `p0` 非空。
                let sub0 = unsafe { *p0 };
                if sub0 == 21 {
                    // SAFETY: `p1` 非空。
                    let m1 = unsafe { *p1 };
                    // SAFETY: `p2` 非空。
                    let m2 = unsafe { *p2 };
                    // SAFETY: `p3` 非空。
                    let m3 = unsafe { *p3 };
                    machine_prefix = Some((m1, m2, m3));
                }
            }
        }
    }

    Ok((raw_bytes, machine_prefix))
}

fn sids_equal(a: Psid, b: Psid) -> bool {
    if a.is_null() || b.is_null() {
        return false;
    }
    // SAFETY: 先校验 `a` 为合法 SID 结构，防止 `EqualSid` 访问损坏头部。
    let va = unsafe { IsValidSid(a) };
    // SAFETY: 校验 `b` 为合法 SID 结构。
    let vb = unsafe { IsValidSid(b) };
    if va == 0 || vb == 0 {
        return false;
    }
    // SAFETY: `a` 与 `b` 均已通过 `IsValidSid` 核验。
    unsafe { EqualSid(a, b) != 0 }
}

fn to_wide_no_nul(s: &OsStr) -> Vec<u16> {
    s.encode_wide().collect()
}

fn to_wide_nul(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(core::iter::once(0)).collect()
}

/// 将路径转换为适合 `GetNamedSecurityInfoW` / `SetNamedSecurityInfoW` 的 UTF-16 NUL 结尾缓冲区：
/// - 常规长度（`< 248` UTF-16 单元）剥离 `\\?\` 前缀以获得最佳系统 API 兼容性；
/// - 超长路径（`>= 248` UTF-16 单元）统一规范化并补齐 `\\?\` 或 `\\?\UNC\` 扩展前缀，防止未预先 `canonicalize` 的深层路径触发 `MAX_PATH` 失败。
fn path_for_security_api(path: &Path) -> Vec<u16> {
    let mut units: Vec<u16> = path.as_os_str().encode_wide().collect();
    let prefix = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let dev_prefix = [b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16];
    let unc_prefix = [
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];

    if !units.starts_with(&prefix)
        && !units.starts_with(&dev_prefix)
        && (units.len() >= 248 || units.contains(&(b'/' as u16)) || !path.is_absolute())
        && let Ok(abs) = std::path::absolute(path)
    {
        units = abs.as_os_str().encode_wide().collect();
    }

    let mut out = if units.starts_with(&unc_prefix) && units.len() < 248 {
        let mut v = Vec::with_capacity(units.len() - 5);
        v.push(b'\\' as u16);
        v.push(b'\\' as u16);
        v.extend_from_slice(&units[8..]);
        v
    } else if units.starts_with(&prefix)
        && units.len() >= 6
        && units[5] == b':' as u16
        && units.len() < 248
    {
        units[4..].to_vec()
    } else if !units.starts_with(&prefix) && !units.starts_with(&dev_prefix) && units.len() >= 248 {
        if units.starts_with(&[b'\\' as u16, b'\\' as u16]) {
            let mut v = Vec::with_capacity(units.len() + 6);
            v.extend_from_slice(&unc_prefix);
            v.extend_from_slice(&units[2..]);
            v
        } else if units.len() >= 3 && units[1] == b':' as u16 && units[2] == b'\\' as u16 {
            let mut v = Vec::with_capacity(units.len() + 4);
            v.extend_from_slice(&prefix);
            v.extend_from_slice(&units);
            v
        } else {
            units
        }
    } else {
        units
    };
    out.push(0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn GetSecurityDescriptorDacl(
            security_descriptor: PSecurityDescriptor,
            dacl_present: *mut WinBool,
            dacl: *mut Pacl,
            dacl_defaulted: *mut WinBool,
        ) -> WinBool;
    }

    fn apply_sddl_dacl(path: &Path, sddl: &str) {
        let wide = to_wide_nul(OsStr::new(sddl));
        let mut sd: PSecurityDescriptor = ptr::null_mut();
        // SAFETY: `wide` 为合法 SDDL 字符串，生成的 `sd` 由 `LocalAllocGuard` 释放。
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                1,
                &mut sd,
                ptr::null_mut(),
            )
        };
        assert_ne!(ok, 0, "解析测试 SDDL {sddl} 失败");
        let _guard = LocalAllocGuard(sd);
        let mut present: WinBool = 0;
        let mut dacl: Pacl = ptr::null_mut();
        let mut defaulted: WinBool = 0;
        // SAFETY: `sd` 有效，提取其中的 DACL 指针。
        let got = unsafe { GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) };
        assert!(got != 0 && present != 0 && !dacl.is_null());
        let mut wpath = path_for_security_api(path);
        // SAFETY: 向独占测试目录写入受保护测试 DACL。
        let rc = unsafe {
            SetNamedSecurityInfoW(
                wpath.as_mut_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                dacl,
                ptr::null_mut(),
            )
        };
        assert_eq!(rc, 0, "写入测试 SDDL {sddl} 失败：Win32 错误 {rc}");
    }

    #[test]
    fn dacl_builders_hit_fast_path_and_handle_split_inherit_only_or_guest_deny_aces() {
        let base = std::env::temp_dir().join(format!(
            "solen-win-acl-unit-{}-{}",
            std::process::id(),
            INSTANCE_SID_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let slot_dir = base.join("slot");
        let owner_dir = base.join("owner-dir");
        let split_ro_dir = base.join("split-ro");
        let io_only_dir = base.join("io-only");
        for d in [&slot_dir, &owner_dir, &split_ro_dir, &io_only_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let owner_file = owner_dir.join("control.json");
        std::fs::write(&owner_file, b"{}").unwrap();

        let host = HostTokenContext::capture().unwrap();
        let sid_system = LocalSid::from_string("S-1-5-18").unwrap();
        let sid_admins = LocalSid::from_string("S-1-5-32-544").unwrap();
        let low_il = LocalSid::from_string("S-1-16-4096").unwrap();
        let sid_everyone = LocalSid::from_string("S-1-1-0").unwrap();
        let sid_users = LocalSid::from_string("S-1-5-32-545").unwrap();
        let slot_canon = std::fs::canonicalize(&slot_dir).unwrap();
        let slot_sid = host.derive_sid(b"rw", &slot_canon).unwrap();

        let wx_sids = WritableWxSids {
            user_sid: host.user_sid(),
            sys_sid: sid_system.as_psid(),
            adm_sid: sid_admins.as_psid(),
            slot_sid: slot_sid.as_psid(),
            low_il_sid: low_il.as_psid(),
        };

        // 1. 可写槽目录首次构建后，第二次检查必须直接命中只读快路径
        ensure_writable_wx_slot_acl(&slot_canon, host.user_sid(), slot_sid.as_psid()).unwrap();
        assert!(
            check_writable_wx_acl_fast(&slot_canon, &wx_sids, true, true),
            "可写槽目录构建后必须命中 check_writable_wx_acl_fast"
        );

        // 2. 宿主私有目录与文件首次收紧后，第二次检查必须直接命中只读快路径
        ensure_owner_only_protected_acl(&owner_dir, host.user_sid()).unwrap();
        assert!(check_owner_only_acl_fast(
            &owner_dir,
            host.user_sid(),
            sid_system.as_psid(),
            sid_admins.as_psid(),
            true,
        ));
        ensure_owner_only_protected_acl(&owner_file, host.user_sid()).unwrap();
        assert!(check_owner_only_acl_fast(
            &owner_file,
            host.user_sid(),
            sid_system.as_psid(),
            sid_admins.as_psid(),
            false,
        ));

        // 3. 带无关 Guest (BG) 拒绝 ACE，且 BUILTIN\Users (BU) 拆分为「仅自身无继承 + OICIIO 仅子项继承」两条 ACE 时，快路径直接放行
        apply_sddl_dacl(
            &split_ro_dir,
            "D:P(D;;GA;;;BG)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;GRGX;;;BU)(A;OICIIO;GRGX;;;BU)",
        );
        let normal_ok = [host.user_sid(), sid_users.as_psid(), sid_everyone.as_psid()];
        let restricted_ok = [
            slot_sid.as_psid(),
            sid_users.as_psid(),
            sid_everyone.as_psid(),
        ];
        let deny_rel = [host.user_sid(), sid_users.as_psid(), sid_everyone.as_psid()];
        assert_eq!(
            check_readonly_acl_fast(
                &split_ro_dir,
                &normal_ok,
                &restricted_ok,
                &deny_rel,
                RX_SPECIFIC_MASK,
                true,
            ),
            (true, true),
            "拆分的多条 BU ACE + 无关 Guest DENY 必须命中快路径，避免无 WRITE_DAC 目录失败"
        );

        // 4. 若目录仅含 INHERIT_ONLY ACE（缺少对目录自身生效的权限），快路径必须返回 false
        apply_sddl_dacl(
            &io_only_dir,
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICIIO;GRGX;;;BU)",
        );
        assert_eq!(
            check_readonly_acl_fast(
                &io_only_dir,
                &normal_ok,
                &restricted_ok,
                &deny_rel,
                RX_SPECIFIC_MASK,
                true,
            ),
            (false, false),
            "仅含 INHERIT_ONLY ACE 的目录不得被快路径误放行"
        );

        // 5. UNC 路径识别
        assert!(is_unc_wide_path(&to_wide_no_nul(OsStr::new(
            r"\\?\UNC\Server\Share\Solen"
        ))));
        assert!(is_unc_wide_path(&to_wide_no_nul(OsStr::new(
            r"\\Server\Share\Solen"
        ))));
        assert!(!is_unc_wide_path(&to_wide_no_nul(OsStr::new(
            r"\\?\C:\Solen\data"
        ))));
        assert!(!is_unc_wide_path(&to_wide_no_nul(OsStr::new(
            r"C:\Solen\data"
        ))));

        // 6. 超 MAX_PATH（>= 248 UTF-16 单元）且未预先 canonicalize 的深层路径收紧与快路径核对
        let seg = "a".repeat(70);
        let long_dir = base.join(&seg).join(&seg).join(&seg).join(&seg);
        assert!(
            long_dir.as_os_str().encode_wide().count() >= 270,
            "测试路径长度须超过 MAX_PATH"
        );
        std::fs::create_dir_all(&long_dir).unwrap();
        let long_file = long_dir.join("verified-track.bin");
        std::fs::write(&long_file, b"long-ok").unwrap();
        restrict_path_to_current_user(&long_dir).unwrap();
        assert!(check_owner_only_acl_fast(
            &long_dir,
            host.user_sid(),
            sid_system.as_psid(),
            sid_admins.as_psid(),
            true,
        ));
        restrict_path_to_current_user(&long_file).unwrap();
        assert!(check_owner_only_acl_fast(
            &long_file,
            host.user_sid(),
            sid_system.as_psid(),
            sid_admins.as_psid(),
            false,
        ));

        // 7. 带 SE_DACL_PROTECTED 且仅授予 SYSTEM/Administrators/OWNER RIGHTS 的迁入子目录（如 Python tempfile.mkdtemp + MoveFileExW）
        // 在对父目录运行 ensure_readonly_acl 与 ensure_writable_wx_slot_acl 时必须自动修补并穿透子树，不能静默保留缺失 SID
        let prot_ro_root = base.join("prot_ro_root");
        let prot_ro_pkg = prot_ro_root.join("pkg");
        let prot_ro_file = prot_ro_pkg.join("mod.py");
        std::fs::create_dir_all(&prot_ro_pkg).unwrap();
        std::fs::write(&prot_ro_file, b"ok = True\n").unwrap();
        apply_sddl_dacl(
            &prot_ro_root,
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;OW)",
        );
        // 先让父目录拿到 sandbox_sid，再把新的 SE_DACL_PROTECTED 子树设为未含 sandbox_sid，模拟二次迁入
        ensure_readonly_acl(
            &prot_ro_root,
            host.user_sid(),
            host.logon_sid(),
            slot_sid.as_psid(),
            ReadonlyAclSpec {
                grant_generic: GENERIC_READ | GENERIC_EXECUTE,
                required_specific: RX_SPECIFIC_MASK,
                inherit_flags: INHERIT_OI_CI,
                protected_mode: ProtectedSubtreeMode::RepairAll,
                cache_key: None,
            },
        )
        .unwrap();
        apply_sddl_dacl(
            &prot_ro_pkg,
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;OW)",
        );
        apply_sddl_dacl(&prot_ro_file, "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)");
        ensure_readonly_acl(
            &prot_ro_root,
            host.user_sid(),
            host.logon_sid(),
            slot_sid.as_psid(),
            ReadonlyAclSpec {
                grant_generic: GENERIC_READ | GENERIC_EXECUTE,
                required_specific: RX_SPECIFIC_MASK,
                inherit_flags: INHERIT_OI_CI,
                protected_mode: ProtectedSubtreeMode::RepairAll,
                cache_key: None,
            },
        )
        .unwrap();
        assert_eq!(
            check_readonly_acl_fast(
                &prot_ro_pkg,
                &normal_ok,
                &restricted_ok,
                &deny_rel,
                RX_SPECIFIC_MASK,
                true,
            ),
            (true, true),
            "受保护子目录必须补齐宿主与 sandbox_sid"
        );
        assert_eq!(
            check_readonly_acl_fast(
                &prot_ro_file,
                &normal_ok,
                &restricted_ok,
                &deny_rel,
                RX_SPECIFIC_MASK,
                false,
            ),
            (true, true),
            "受保护子文件必须补齐宿主与 sandbox_sid"
        );

        let prot_rw_root = base.join("prot_rw_root");
        let prot_rw_sub = prot_rw_root.join("sub");
        let prot_rw_file = prot_rw_sub.join("data.txt");
        std::fs::create_dir_all(&prot_rw_sub).unwrap();
        std::fs::write(&prot_rw_file, b"hello").unwrap();
        ensure_writable_wx_slot_acl(&prot_rw_root, host.user_sid(), slot_sid.as_psid()).unwrap();
        apply_sddl_dacl(
            &prot_rw_sub,
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;OW)",
        );
        apply_sddl_dacl(&prot_rw_file, "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)");
        ensure_writable_wx_slot_acl(&prot_rw_root, host.user_sid(), slot_sid.as_psid()).unwrap();
        assert!(check_writable_wx_acl_fast(
            &prot_rw_sub,
            &wx_sids,
            true,
            false
        ));
        assert!(check_writable_wx_acl_fast(
            &prot_rw_file,
            &wx_sids,
            false,
            false
        ));

        // 7b. 被修补的槽内子项必须解除 SE_DACL_PROTECTED，槽改名转正后（commit_ephemeral_account 语义）可平滑继承新 SID
        let prot_rw_promoted = base.join("prot_rw_promoted");
        std::fs::rename(&prot_rw_root, &prot_rw_promoted).unwrap();
        let promoted_canon = std::fs::canonicalize(&prot_rw_promoted).unwrap();
        let new_slot_sid = host.derive_sid(b"rw", &promoted_canon).unwrap();
        ensure_writable_wx_slot_acl(&promoted_canon, host.user_sid(), new_slot_sid.as_psid())
            .unwrap();
        let new_wx_sids = WritableWxSids {
            slot_sid: new_slot_sid.as_psid(),
            ..wx_sids
        };
        assert!(check_writable_wx_acl_fast(
            &prot_rw_promoted.join("sub"),
            &new_wx_sids,
            true,
            false
        ));
        assert!(check_writable_wx_acl_fast(
            &prot_rw_promoted.join("sub/data.txt"),
            &new_wx_sids,
            false,
            false
        ));

        // 7c. 隐式 Medium IL（sacl == null）且带 SE_DACL_PROTECTED + user_sid 的宿主私有子项不得被误判为 NeedsRepair
        let owner_no_sacl = prot_rw_promoted.join("host-private-no-sacl");
        std::fs::create_dir_all(&owner_no_sacl).unwrap();
        ensure_owner_only_protected_acl(&owner_no_sacl, host.user_sid()).unwrap();
        assert!(
            check_writable_wx_acl_state(&owner_no_sacl, &new_wx_sids, true, false)
                == WritableWxCheck::SkipOwnerProtected
        );
        ensure_writable_wx_slot_acl(&promoted_canon, host.user_sid(), new_slot_sid.as_psid())
            .unwrap();
        assert!(check_owner_only_acl_fast(
            &owner_no_sacl,
            host.user_sid(),
            sid_system.as_psid(),
            sid_admins.as_psid(),
            true,
        ));

        let _ = std::fs::remove_dir_all(&base);
    }
}
