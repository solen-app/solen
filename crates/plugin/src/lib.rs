//! 插件的清单、声明式网址认领、第 1 版协议类型、进程管理、安装、仓库索引与一致性检查；不依赖任务、存储与界面。

mod archive;
pub mod claims;
pub mod compat;
pub mod conformance;
pub mod install;
pub mod lock;
pub mod manifest;
pub mod protocol;
pub mod registry;
pub mod runner;
pub mod runtime;

pub use crate::claims::{
    ClaimDecision, ClaimIndex, HostOverlap, InvariantViolation, LookupError, PluginClaims,
    RuleTrace,
};
pub use crate::compat::{HostCompat, IncompatReason, MIN_CAPABILITY_SOLEN_VERSION, SolenVersion};
pub use crate::install::{
    BoxFuture, Fetch, FetchError, FetchRequest, Home, InstallError, InstallProgress, InstallStage,
    Package, Staged,
};
pub use crate::lock::{LOCK_FILE, Lock, TARGET, Wheel};
pub use crate::manifest::{
    ChannelSpec, ClaimRule, ClaimsSource, EnumOption, HostPattern, Isolation, LoadError,
    LoadedPlugin, Manifest, ManifestError, Op, PROTOCOL_VERSION, Permission, Refuse, RuntimeKind,
    SettingDef, SettingKind, Translations, UnisolatedReason, validate_rel_path,
};
pub use crate::protocol::{
    ClaimAnswer, ConnectionFault, Cookie, CookieReason, DownloadBy, DownloadRequest, Entry, Format,
    FormatKey, HelloAck, HookKind, KEY_RAW_LIMIT, KeyRequest, Live, Media, OptionItem, PluginError,
    Protocol, Redirect, ResolveOutput, ResolveRequest, SearchItem, SearchOutput, SegmentRequest,
    Size, Track,
};
pub use crate::registry::{
    ChannelSelectionError, History, Index, Listing, Release, UpdateCandidate, Wheels,
};
pub use crate::runner::{
    HookSession, PYTHON_SDK, Runner, RunnerConfig, WORKERS, clean_command, materialize_sdk, site_of,
};
pub use crate::runtime::{Bundle, Bundled};
pub use solen_sandbox::{
    Backend as SandboxBackend, Support as SandboxSupport,
    UnsupportedReason as SandboxUnsupportedReason, support as sandbox_support,
};
