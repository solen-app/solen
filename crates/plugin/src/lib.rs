//! 插件的清单、声明式网址认领、第 1 版协议类型、进程管理与一致性检查；不依赖任务、存储与界面。

pub mod claims;
pub mod conformance;
pub mod manifest;
pub mod protocol;
pub mod runner;

pub use crate::claims::{
    ClaimDecision, ClaimIndex, HostOverlap, InvariantViolation, LookupError, PluginClaims,
    RuleTrace,
};
pub use crate::manifest::{
    ChannelSpec, ClaimRule, ClaimsSource, EnumOption, HostPattern, Isolation, LoadedPlugin,
    Manifest, ManifestError, Op, PROTOCOL_VERSION, Permission, Refuse, RuntimeKind, SettingDef,
    SettingKind, UnisolatedReason, validate_rel_path,
};
pub use crate::protocol::{
    ClaimAnswer, ConnectionFault, Cookie, CookieReason, DownloadBy, DownloadRequest, Entry, Format,
    FormatKey, HelloAck, HookKind, Live, Media, OptionItem, PluginError, Protocol, Redirect,
    ResolveOutput, ResolveRequest, SearchItem, SearchOutput, Size, Track,
};
pub use crate::runner::{
    PYTHON_SDK, Runner, RunnerConfig, WORKERS, clean_command, materialize_sdk, site_of,
};
pub use hs_dlx_sandbox::{
    Backend as SandboxBackend, Support as SandboxSupport,
    UnsupportedReason as SandboxUnsupportedReason, support as sandbox_support,
};
