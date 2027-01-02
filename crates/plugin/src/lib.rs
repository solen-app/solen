//! 插件的清单、声明式网址认领、第 1 版协议类型、进程管理、安装、仓库索引与一致性检查；不依赖任务、存储与界面。

mod archive;
pub mod claims;
pub mod compat;
pub mod conformance;
pub mod contracts;
pub mod host_ops;
pub mod install;
pub mod lock;
pub mod manifest;
pub mod multiplex;
pub mod protocol;
pub mod registry;
pub mod runner;
pub mod runtime;
pub mod ui;

pub use crate::claims::{
    ClaimCandidateMatch, ClaimDecision, ClaimIndex, HostOverlap, InvariantViolation, LookupError,
    PasteClaimScan, PluginClaims, RuleTrace,
};
pub use crate::compat::{
    HostCompat, IncompatReason, MIN_CAPABILITY_SOLEN_VERSION, MIN_INSTANCE_PRESETS_SOLEN_VERSION,
    MIN_PROTOCOL_V3_SOLEN_VERSION, SolenVersion,
};
pub use crate::contracts::{
    AttrKey, AttrValue, CONTRACT_VERSION_1, ClaimsContractSpec, CloudChecksum, CloudChecksumAlgo,
    CloudCleanupOutput, CloudContractSpec, CloudFileItem, CloudFilesOutput, CloudLinkOutput,
    CloudOffloadOutput, CloudPollOutput, CloudPollPhase, CloudScheme, ContainerRef,
    ContractDownloadItem, ContractImage, ContractKind, FiniteF64, GenericAttrs,
    GenericContainerRef, GenericContractSpec, GenericFilter, GenericFilterKind,
    GenericFilterOption, GenericHeader, GenericItem, GenericItemOpen, GenericListEntry,
    GenericListQuery, GenericPage, GenericPathCrumb, GenericSearchSpec, GenericSection,
    GenericSelectMode, GenericSort, GenericSortOption, GenericSubscribe, GenericTabOption,
    GenericTabs, GenericView, IdentityKey, ImageAspect, InstanceCallPayload, InstanceImportMode,
    InstancePresetSpec, InstancesSpec, MAX_CURSOR_BYTES, MAX_GENERIC_BADGE_CHARS,
    MAX_GENERIC_BADGES, MAX_GENERIC_CHIPS_TITLE_CHARS, MAX_GENERIC_COLUMNS,
    MAX_GENERIC_DESCRIPTION_CHARS, MAX_GENERIC_FILTERS, MAX_GENERIC_LISTS, MAX_GENERIC_TABS,
    MAX_POSTPROCESS_ACTIONS, MAX_POSTPROCESS_PARAM_OPTIONS, MAX_POSTPROCESS_PARAMS,
    PLUGIN_CACHE_IMAGE_PREFIX, PLUGIN_MANIFEST_ICON_URI, PostprocessActionSpec,
    PostprocessContractSpec, PostprocessMediaKind, PostprocessParamOption, PostprocessParamSpec,
    PostprocessProgress, PostprocessRunOutput, PostprocessRunRequest, ProvidesSpec,
    ResolveUrlOutput, StorageContainerRef, StorageContractSpec, StorageEntry, StorageListOutput,
    StorageResolveOutput, StorageRoot, StorageRootKind, TorrentContractSpec, TorrentFileEntry,
    TorrentSearchItem, TorrentSearchOutput, TorrentSearchQuery, ValidateInstanceOutput,
    VideoBrowseQuery, VideoCatalogFilters, VideoCategoriesOutput, VideoCategory, VideoCategoryKind,
    VideoContainerRef, VideoContractSpec, VideoDetail, VideoEpisode, VideoIdentities, VideoLine,
    VideoLineFormat, VideoResolveKind, VideoResolveOutput, VideoSortOption, VideoSubCategory,
    VideoWork, VideoWorkPage, default_supported_contracts, normalize_infohash,
    parse_cloud_cleanup_ok, parse_cloud_files_ok, parse_cloud_link_ok, parse_cloud_offload_ok,
    parse_cloud_poll_ok, parse_generic_page_ok, parse_postprocess_run_ok, parse_resolve_url_ok,
    parse_storage_list_ok, parse_storage_resolve_ok, parse_storage_roots_ok,
    parse_torrent_files_ok, parse_torrent_search_ok, parse_validate_instance_ok,
    parse_video_categories_ok, parse_video_detail_ok, parse_video_resolve_ok, parse_video_works_ok,
    runtime_hello_contracts, validate_and_normalize_generic_page, validate_contract_image_ref,
    validate_cursor, validate_http_url, validate_https_image_url, validate_path_string,
    validate_public_image_url, validate_video_poster_ref,
};
pub use crate::install::{
    BoxFuture, Fetch, FetchError, FetchRequest, Home, InstallError, InstallProgress, InstallStage,
    Package, Staged,
};
pub use crate::lock::{LOCK_FILE, Lock, TARGET, Wheel};
pub use crate::manifest::{
    ChannelSpec, ClaimRule, ClaimsSource, EnumOption, HostPattern, Isolation, LoadError,
    LoadedPlugin, Manifest, ManifestError, Op, PROTOCOL_V2, PROTOCOL_V3, PROTOCOL_VERSION,
    Permission, Refuse, RuntimeKind, SessionMode, SessionScope, SessionSpec, SettingDef,
    SettingKind, Translations, UI_PROTOCOL_V1, UI_PROTOCOL_V2, UiEntry, UiEntryOp, UiSpec,
    UnisolatedReason, validate_rel_path,
};
pub use crate::multiplex::{SessionRole, SlotGateRegistry, SlotKey};
pub use crate::protocol::{
    ClaimAnswer, ConnectionFault, Cookie, CookieReason, DownloadBy, DownloadRequest, Entry, Format,
    FormatKey, HelloAck, HookKind, KEY_RAW_LIMIT, KeyRequest, Live, Media, OptionItem, PluginError,
    Protocol, Redirect, ResolveOutput, ResolveRequest, SearchItem, SearchOutput, SegmentRequest,
    Size, SubtitleTrack, Track, is_unsafe_extension,
};
pub use crate::registry::{
    ChannelSelectionError, History, Index, Listing, Release, UpdateCandidate, Wheels,
};
pub use crate::runner::{
    CloudOffloadRequest, FlowSession, HookSession, LOCAL_SLOT_BUSY_REASON, PYTHON_SDK,
    PostprocessRunLease, QUICKJS_SDK, Runner, RunnerConfig, WORKERS, clean_spawn_spec,
    materialize_qjs_sdk, materialize_sdk, site_of,
};
pub use crate::runtime::{Bundle, Bundled};
pub use crate::ui::{
    AccountMeta, AccountReason, BrowseStep, LoginStep, MAX_MULTI_SELECTION, MAX_QR_EXPIRES_SECS,
    MAX_QR_PAYLOAD_BYTES, MAX_VIEW_JSON_BYTES, MIN_QR_EXPIRES_SECS, MIN_QR_POLL_MS, NoteTone,
    UiAction, UiBlock, UiEnumOption, UiField, UiListItem, UiSubmitError, UiView, account_dir_key,
    parse_browse_step, parse_browse_step_for_ui, parse_login_step, validate_account_id,
    validate_ui_key,
};
pub use solen_sandbox::{
    Backend as SandboxBackend, Support as SandboxSupport,
    UnsupportedReason as SandboxUnsupportedReason, VerifiedFileProblem, ensure_verified_dir,
    open_verified_regular_file, restrict_path_to_current_user, support as sandbox_support,
    support_for_path as sandbox_support_for_path, verify_dir_tree_no_reparse,
    verify_no_reparse_under,
};
