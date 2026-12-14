//! Windows 插件子进程隔离与进程树生命周期管理：
//! 1. **Job Object 进程树原子回收**：所有子进程（无论是否启用沙盒隔离）均以 `CREATE_SUSPENDED` 启动，
//!    先通过 `AssignProcessToJobObject` 绑定至带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`（且不开启 breakaway）的独立匿名
//!    Job Object，再调用 `ResumeThread`，确保强杀或宿主异常崩溃时由 Windows 内核原子终止整棵子孙进程树并即时释放文件锁。
//! 2. **显式句柄继承白名单**：通过 `STARTUPINFOEXW` 的 `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 严格限定仅继承标准输入/输出/错误管道，
//!    防止宿主进程的 SQLite、套接字或其他句柄泄漏至插件子进程。
//! 3. **受限主令牌 + 按路径确定性隔离 SID 双重 DACL 校验 + 低完整性级别（Low IL）**：
//!    对未声明 `browser-cookies` 的插件子进程，移除除 `SeChangeNotifyPrivilege` 外的全部特权、禁用管理员与高权组，
//!    在 `RestrictedSids` 中仅列入最小系统运行组与当前策略显式授权路径派生的 128-bit 隔离 SID（不含当前用户 `User SID`），
//!    将完整性级别降为 `Low Mandatory Level`（`S-1-16-4096`），配合目录受保护 DACL 实现按槽读写隔离与 W^X 可写目录禁执行。

use std::ffi::{OsStr, c_void};
use std::fmt;
use std::future::Future;
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
use std::os::windows::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::ExitStatus;
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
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

const GENERIC_ALL: Dword = 0x1000_0000;
const GENERIC_EXECUTE: Dword = 0x2000_0000;
const GENERIC_WRITE: Dword = 0x4000_0000;
const GENERIC_READ: Dword = 0x8000_0000;

const FILE_EXECUTE: Dword = 0x0000_0020;
const FILE_TRAVERSE: Dword = 0x0000_0020;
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
const INHERIT_OI_CI: Dword = 0x0000_0003;
const INHERIT_CI_ONLY: Dword = 0x0000_0002;
const INHERIT_NONE: Dword = 0x0000_0000;

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
const SYSTEM_MANDATORY_LABEL_ACE_TYPE: u8 = 0x11;

const SE_DACL_PROTECTED: Word = 0x1000;
const SE_FILE_OBJECT: u32 = 1;
const DACL_SECURITY_INFORMATION: Dword = 0x0000_0004;
const LABEL_SECURITY_INFORMATION: Dword = 0x0000_0010;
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
const DETACHED_PROCESS: Dword = 0x0000_0008;
const CREATE_UNICODE_ENVIRONMENT: Dword = 0x0000_0400;
const EXTENDED_STARTUPINFO_PRESENT: Dword = 0x0008_0000;
const CREATE_NO_WINDOW: Dword = 0x0800_0000;
const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;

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

type WaitOrTimerCallback = unsafe extern "system" fn(*mut c_void, bool);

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
struct AllocatedSid(Psid);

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
        Ok(Self(raw))
    }

    fn as_psid(&self) -> Psid {
        self.0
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

unsafe extern "system" fn process_wait_callback(context: *mut c_void, _timer_fired: bool) {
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

/// 探测给定数据目录路径所在卷是否同时支持持久文件权限（`FILE_PERSISTENT_ACLS`）。
pub(crate) fn detect_for_path(data_path: &Path) -> Support {
    let base = detect();
    let Support::Supported(backend) = base else {
        return base;
    };
    match existing_ancestor_supports_acls(data_path) {
        Ok(true) => Support::Supported(backend),
        Ok(false) => Support::Unsupported(UnsupportedReason::FilesystemLacksAcls),
        // 目标及所有祖先均无法探测时保守维持系统能力结论，由实际创建/挂载阶段报错
        Err(_) => Support::Supported(backend),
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

    let job = create_kill_on_close_job()?;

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
        // 隔离插件使用 `DETACHED_PROCESS` 避免受限令牌派生隐藏 `conhost.exe` 访问受阻的 `HKCU\Console`。
        let flags = CREATE_SUSPENDED
            | DETACHED_PROCESS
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

fn create_kill_on_close_job() -> Result<WinHandle, SpawnError> {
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
        // 同时既不向其他沙盒进程暴露本实例内核对象，也不改变 NTFS 可写槽目录的 W^X 继承权限。
        let default_entries = [
            make_explicit_access(sid_system.as_psid(), GENERIC_ALL, INHERIT_NONE),
            make_explicit_access(sid_admins.as_psid(), GENERIC_ALL, INHERIT_NONE),
            make_explicit_access(self.user_sid, GENERIC_ALL, INHERIT_NONE),
            make_explicit_access(instance_sid.as_psid(), GENERIC_ALL, INHERIT_NONE),
        ];
        let mut default_dacl_raw: Pacl = ptr::null_mut();
        // SAFETY: `default_entries` 栈上数组存活，生成的 `default_dacl_raw` 由 `LocalFree` 释放。
        let dacl_rc = unsafe {
            SetEntriesInAclW(
                default_entries.len() as Dword,
                default_entries.as_ptr(),
                ptr::null_mut(),
                &mut default_dacl_raw,
            )
        };
        if dacl_rc != 0 || default_dacl_raw.is_null() {
            return Err(Error::Setup(format!(
                "构建受限令牌默认 DACL 失败：Win32 错误 {dacl_rc}"
            )));
        }
        let _default_dacl_guard = LocalAllocGuard(default_dacl_raw);
        let tdd = TokenDefaultDacl {
            default_dacl: default_dacl_raw,
        };
        let tdd_ptr = (&raw const tdd).cast::<c_void>();
        let tdd_len = core::mem::size_of::<TokenDefaultDacl>() as Dword;
        // SAFETY: `rest_raw` 具备 `TOKEN_ADJUST_DEFAULT` 权限，`tdd` 在调用期间有效。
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
                sid.as_psid(),
                GENERIC_READ | GENERIC_EXECUTE,
                RX_SPECIFIC_MASK,
                INHERIT_OI_CI,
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
                sid.as_psid(),
                GENERIC_READ | GENERIC_EXECUTE,
                RX_SPECIFIC_MASK,
                INHERIT_OI_CI,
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
                sid.as_psid(),
                GENERIC_READ,
                RO_SPECIFIC_MASK,
                INHERIT_OI_CI,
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
                sid.as_psid(),
                GENERIC_READ | GENERIC_EXECUTE,
                RX_SPECIFIC_MASK,
                INHERIT_NONE,
            )?;
            sandbox_sids.push(sid);
        }
    }

    for dir in &policy.read_write_dirs {
        if !dir.exists() {
            continue;
        }
        let canon = canonicalize_required(dir, "打开可写沙盒目录")?;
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

/// 确保只读/可执行路径同时满足受限令牌的 `NormalSids` 与 `RestrictedSids` 双重 DACL 校验：
/// - 若顶层 DACL 无拒绝项，且两重列表各有至少一个允许主体满足所需掩码与继承位，0ms 直接跳过写操作；
/// - 否则按需仅为缺失侧补充 ACE（`NormalSids` 缺失个体 `user_sid` 时授予宿主 `GENERIC_ALL` 保留完整控制与删除权，绝不用只读 `SET_ACCESS` 降级宿主自身权限；`RestrictedSids` 缺失时授予 `sandbox_sid` 最小只读/执行 `grant_generic`）。
fn ensure_readonly_acl(
    path: &Path,
    user_sid: Psid,
    sandbox_sid: Psid,
    grant_generic: Dword,
    required_specific: Dword,
    inherit_flags: Dword,
) -> Result<(), Error> {
    let sid_everyone = LocalSid::from_string("S-1-1-0")?;
    let sid_users = LocalSid::from_string("S-1-5-32-545")?;
    let normal_ok = [user_sid, sid_users.as_psid(), sid_everyone.as_psid()];
    let restricted_ok = [sandbox_sid, sid_users.as_psid(), sid_everyone.as_psid()];

    let (has_normal, has_restricted) = check_readonly_acl_fast(
        path,
        &normal_ok,
        &restricted_ok,
        required_specific,
        inherit_flags as u8,
    );
    if has_normal && has_restricted {
        return Ok(());
    }

    let _guard = ACL_MUTATION_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (has_normal, has_restricted) = check_readonly_acl_fast(
        path,
        &normal_ok,
        &restricted_ok,
        required_specific,
        inherit_flags as u8,
    );
    if has_normal && has_restricted {
        return Ok(());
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
        entries.push(make_explicit_access(user_sid, GENERIC_ALL, inherit_flags));
    }
    if !has_restricted {
        entries.push(make_explicit_access(
            sandbox_sid,
            grant_generic,
            inherit_flags,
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
    Ok(())
}

/// 确保可写槽目录具备受保护 DACL（仅 `SYSTEM`、`Administrators`、当前 `user_sid` 完全控制，加唯一 `slot_sid` 的 W^X 无执行读写与仅容器遍历位）及 `Low Mandatory Level` 标签。
fn ensure_writable_wx_slot_acl(path: &Path, user_sid: Psid, slot_sid: Psid) -> Result<(), Error> {
    let sid_system = LocalSid::from_string("S-1-5-18")?;
    let sid_admins = LocalSid::from_string("S-1-5-32-544")?;
    let low_il = LocalSid::from_string("S-1-16-4096")?;

    if check_writable_wx_acl_fast(
        path,
        user_sid,
        sid_system.as_psid(),
        sid_admins.as_psid(),
        slot_sid,
        low_il.as_psid(),
    ) {
        return Ok(());
    }

    let _guard = ACL_MUTATION_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if check_writable_wx_acl_fast(
        path,
        user_sid,
        sid_system.as_psid(),
        sid_admins.as_psid(),
        slot_sid,
        low_il.as_psid(),
    ) {
        return Ok(());
    }

    let entries = [
        make_explicit_access(sid_system.as_psid(), GENERIC_ALL, INHERIT_OI_CI),
        make_explicit_access(sid_admins.as_psid(), GENERIC_ALL, INHERIT_OI_CI),
        make_explicit_access(user_sid, GENERIC_ALL, INHERIT_OI_CI),
        make_explicit_access(slot_sid, RW_NO_EXEC_MASK, INHERIT_OI_CI),
        make_explicit_access(slot_sid, FILE_TRAVERSE, INHERIT_CI_ONLY),
    ];

    let mut new_dacl_raw: Pacl = ptr::null_mut();
    // SAFETY: `entries` 栈上数组存活且传 `old_acl = null` 生成全新的干净 DACL（零历史孤儿 SID 残留）。
    let rc = unsafe {
        SetEntriesInAclW(
            entries.len() as Dword,
            entries.as_ptr(),
            ptr::null_mut(),
            &mut new_dacl_raw,
        )
    };
    if rc != 0 {
        return Err(Error::Setup(format!(
            "构建可写沙盒目录 {} 的 W^X DACL 失败：Win32 错误 {rc}",
            path.display()
        )));
    }
    let _acl_guard = LocalAllocGuard(new_dacl_raw);

    let mut wpath = path_for_security_api(path);
    // SAFETY: 写入受保护 DACL，阻断父目录（如 `D:\`）的 `BUILTIN\Users` 继承。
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
            "写入可写沙盒目录 {} 的 W^X DACL 失败：Win32 错误 {rc2}",
            path.display()
        )));
    }

    let label_sddl = to_wide_nul(OsStr::new("S:(ML;OICI;NW;;;LW)"));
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

    // SAFETY: 对可写沙盒目录设置 `Low Mandatory Level` 继承标签。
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
            "写入可写沙盒目录 {} 的低完整性标签失败：Win32 错误 {rc3}",
            path.display()
        )));
    }
    Ok(())
}

fn ensure_owner_only_protected_acl(path: &Path, user_sid: Psid) -> Result<(), Error> {
    let sid_system = LocalSid::from_string("S-1-5-18")?;
    let sid_admins = LocalSid::from_string("S-1-5-32-544")?;
    let is_dir = path.is_dir();
    let req_inherit = if is_dir {
        OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
    } else {
        0
    };

    if check_owner_only_acl_fast(
        path,
        user_sid,
        sid_system.as_psid(),
        sid_admins.as_psid(),
        req_inherit,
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
        req_inherit,
    ) {
        return Ok(());
    }

    let inherit = if is_dir { INHERIT_OI_CI } else { INHERIT_NONE };
    let entries = [
        make_explicit_access(sid_system.as_psid(), GENERIC_ALL, inherit),
        make_explicit_access(sid_admins.as_psid(), GENERIC_ALL, inherit),
        make_explicit_access(user_sid, GENERIC_ALL, inherit),
    ];

    let mut new_dacl_raw: Pacl = ptr::null_mut();
    // SAFETY: `entries` 在栈上有效，传空 `old_acl` 生成仅含系统、管理员与当前用户的干净 DACL。
    let rc = unsafe {
        SetEntriesInAclW(
            entries.len() as Dword,
            entries.as_ptr(),
            ptr::null_mut(),
            &mut new_dacl_raw,
        )
    };
    if rc != 0 {
        return Err(Error::Setup(format!(
            "构建私有路径 {} 的 DACL 失败：Win32 错误 {rc}",
            path.display()
        )));
    }
    let _acl_guard = LocalAllocGuard(new_dacl_raw);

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

fn check_readonly_acl_fast(
    path: &Path,
    normal_acceptable: &[Psid],
    restricted_acceptable: &[Psid],
    required_specific: Dword,
    required_inherit: u8,
) -> (bool, bool) {
    let wpath = path_for_security_api(path);
    let mut dacl: Pacl = ptr::null_mut();
    let mut sd_raw: PSecurityDescriptor = ptr::null_mut();
    // SAFETY: 只读读取路径顶层 DACL。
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
        return (false, false);
    }
    let _sd_guard = LocalAllocGuard(sd_raw);
    if dacl.is_null() {
        return (true, true);
    }

    let Some(aces) = inspect_acl_aces(dacl) else {
        return (false, false);
    };
    if aces.iter().any(|a| a.ace_type == ACCESS_DENIED_ACE_TYPE) {
        return (false, false);
    }
    let matches_group = |sids: &[Psid]| {
        aces.iter().any(|a| {
            a.ace_type == ACCESS_ALLOWED_ACE_TYPE
                && (a.ace_flags & required_inherit) == required_inherit
                && (expand_file_generic_mask(a.mask) & required_specific) == required_specific
                && sids.iter().any(|&s| sids_equal(a.sid, s))
        })
    };
    (
        matches_group(normal_acceptable),
        matches_group(restricted_acceptable),
    )
}

fn check_writable_wx_acl_fast(
    path: &Path,
    user_sid: Psid,
    sys_sid: Psid,
    adm_sid: Psid,
    slot_sid: Psid,
    low_il_sid: Psid,
) -> bool {
    let wpath = path_for_security_api(path);
    let mut dacl: Pacl = ptr::null_mut();
    let mut sacl: Pacl = ptr::null_mut();
    let mut sd_raw: PSecurityDescriptor = ptr::null_mut();
    // SAFETY: 只读查询路径顶层 DACL 与完整性标签 SACL。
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
    if rc != 0 || dacl.is_null() || sacl.is_null() {
        return false;
    }
    let _sd_guard = LocalAllocGuard(sd_raw);

    if !is_dacl_protected(sd_raw) {
        return false;
    }

    let Some(aces) = inspect_acl_aces(dacl) else {
        return false;
    };
    let allowed_owners = [user_sid, sys_sid, adm_sid];
    let mut has_user_full = false;
    let mut has_slot_rw_no_exec = false;
    let mut has_slot_dir_traverse = false;

    for ace in &aces {
        if ace.ace_type != ACCESS_ALLOWED_ACE_TYPE {
            return false;
        }
        let expanded = expand_file_generic_mask(ace.mask);
        if sids_equal(ace.sid, slot_sid) {
            let oi = (ace.ace_flags & OBJECT_INHERIT_ACE) != 0;
            let ci = (ace.ace_flags & CONTAINER_INHERIT_ACE) != 0;
            // 任何授予对象继承（文件级）的 slot_sid ACE 严禁携带 FILE_EXECUTE
            if oi && (expanded & FILE_EXECUTE) != 0 {
                return false;
            }
            if oi
                && ci
                && (expanded & RW_NO_EXEC_MASK) == RW_NO_EXEC_MASK
                && (expanded & FILE_EXECUTE) == 0
            {
                has_slot_rw_no_exec = true;
            }
            if !oi && ci && (expanded & FILE_TRAVERSE) == FILE_TRAVERSE {
                has_slot_dir_traverse = true;
            }
        } else if allowed_owners.iter().any(|&s| sids_equal(ace.sid, s)) {
            if sids_equal(ace.sid, user_sid) && (expanded & RW_NO_EXEC_MASK) == RW_NO_EXEC_MASK {
                has_user_full = true;
            }
        } else {
            // 存在其他陌生 SID（如旧槽 SID 或 BUILTIN\Users），需重写清理
            return false;
        }
    }

    if !(has_user_full && has_slot_rw_no_exec && has_slot_dir_traverse) {
        return false;
    }

    let Some(sacl_aces) = inspect_acl_aces(sacl) else {
        return false;
    };
    let req_inh = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
    sacl_aces.iter().any(|a| {
        a.ace_type == SYSTEM_MANDATORY_LABEL_ACE_TYPE
            && (a.ace_flags & req_inh) == req_inh
            && sids_equal(a.sid, low_il_sid)
    })
}

fn check_owner_only_acl_fast(
    path: &Path,
    user_sid: Psid,
    sys_sid: Psid,
    adm_sid: Psid,
    req_inherit: u8,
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
    let mut user_ok = false;
    for ace in &aces {
        if ace.ace_type != ACCESS_ALLOWED_ACE_TYPE {
            return false;
        }
        if !allowed.iter().any(|&s| sids_equal(ace.sid, s)) {
            return false;
        }
        if sids_equal(ace.sid, user_sid)
            && (ace.ace_flags & req_inherit) == req_inherit
            && (expand_file_generic_mask(ace.mask) & RW_NO_EXEC_MASK) == RW_NO_EXEC_MASK
        {
            user_ok = true;
        }
    }
    user_ok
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

/// 将 `canonicalize` 返回的路径转换为适合 `GetNamedSecurityInfoW` / `SetNamedSecurityInfoW` 的 UTF-16 NUL 结尾缓冲区（常规长度下剥离 `\\?\` 前缀以获得最佳兼容性）。
fn path_for_security_api(path: &Path) -> Vec<u16> {
    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    // `\\?\` = [92, 92, 63, 92]
    let prefix = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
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
    } else {
        units
    };
    out.push(0);
    out
}
