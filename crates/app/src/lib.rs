//! 桌面应用的业务层：任务与设置的存储、任务的生命周期与节流后的进度，建在 hs-m3u8-core（HLS 与单个文件）与
//! solen-torrent（BT）之上，不依赖界面框架。

mod actions;
pub mod batch;
pub mod batch_rules;
mod batch_store;
pub mod browser;
mod category;
mod checksum;
mod crash;
pub mod curl;
mod data_dir;
mod diagnosis;
mod diagnostics;
mod error;
mod failure;
mod failure_detail;
mod file;
pub mod flv_live;
pub mod image_proxy;
pub mod intake;
mod language;
mod legacy;
pub mod live_reservation;
pub mod local_cookies;
mod naming;
mod netcheck;
pub mod page;
mod places;
mod places_store;
mod plugins;
pub mod postprocess;
mod postprocess_store;
mod preference;
mod proxy_probe;
mod public_trackers;
mod recording;
pub mod redact;
pub mod schedule;
mod service;
mod settings;
mod socks;
pub mod special_link;
mod store;
mod stream;
mod stream_hls;
mod task;
pub mod toolbox;
mod torrent;
pub mod transcode;
mod transcode_store;
mod update;
mod update_live;
pub mod video;
mod video_store;
pub mod web;

pub use actions::{
    Action, DoneTarget, Plan, Situation, done_target_for_cloud, done_target_for_torrent,
    is_executable_file, plan,
};
pub use batch::{
    Batch, BatchAttention, BatchDraft, BatchDuplicate, BatchEntryInput, BatchId, BatchItem,
    BatchItemId, BatchItemOverride, BatchMediaKind, BatchParsedInput, BatchPhase, BatchPreferences,
    BatchProbeMeta, BatchProbeState, BatchSource, BatchTaskRule, BatchUnusable, EffectiveTrack,
    MergedBasis, RawContentId, SuspectedBasis, apply_naming_template, magnet_info_hash,
    preview_first_file_name, strong_origin_etag,
};
pub use batch_rules::{
    BatchExcludeReason, BatchPathConflict, BatchPreferenceMask, BatchPreviewEntry, BatchRule,
    BatchRuleId, BatchSubmissionPreview, EffectiveItemConfig, item_effective_extension,
    match_best_rule, preview_batch_submission, resolve_item_effective, scan_existing_disk_keys,
    validate_relative_subfolder,
};
pub use browser::{
    BrowserConnection, BrowserKind, BrowserRegistration, BrowserSettings, BrowserStatus,
    BrowserSubmission, CHROME_WEB_STORE_EXTENSION_ID, CHROMIUM_EXTENSION_ID,
    DEFAULT_MIN_SIZE_BYTES, EDGE_ADDONS_EXTENSION_ID, ExtensionCookieItem, ExtensionCookieQuery,
    ExtensionCookieResult, ExtensionCookieState, FIREFOX_EXTENSION_ID, MIN_EXTENSION_VERSION,
    NATIVE_HOST_NAME, RegistrationIssue, ScopedCookieStore, cookie_auth_site_label,
    extension_site_matches_url, filter_extension_cookies_for_url, normalize_excluded_sites,
    normalize_extensions, parse_browser_extensions, parse_site_host,
    validate_and_convert_extension_cookies, validate_browser_scoped_cookies,
};
pub use category::{Category, CategoryRule, CategoryRules, parse_extensions};
pub use checksum::{
    ChecksumAlgorithm, ChecksumMatch, ChecksumMode, Checksums, Gcid, compare as compare_checksum,
    compute as compute_checksum, compute_algorithm as compute_checksum_algorithm, gcid_piece_size,
    parse_expected as parse_expected_checksum, sha256_hex,
};
pub use crash::{set_crash_dir, write_crash_log, write_startup_error_log};
pub use data_dir::{DataDir, clear_relaunch_retry, take_relaunch_retry, write_relaunch_retry};
pub use diagnosis::{Check, CheckItem, CheckLevel};
pub use diagnostics::{
    BUILD_COMMIT, DiagnosticsContext, DiagnosticsReport, RendererSummary,
    default_diagnostics_filename, is_excluded_path,
};
pub use error::{BatchError, Error, IoAction, RepositoryError, TimeoutAction};
pub use failure::{
    ConnectionKind, Failure, FailureDetail, FailureKind, HttpFailureDetail, LiveOfflineState,
    is_expired_download, live_offline_state, maybe_a_page,
};
pub use failure_detail::{
    format_integrity_failure, format_leftover, format_merge_unsupported,
    translate_stream_probe_reason,
};
pub use flv_live::{FlvLiveProgress, FlvLiveStage};
pub use hs_m3u8_core::SubtitleSupport;
pub use intake::{Intake, Rejected};
pub use language::{Language, ReportText};
pub use live_reservation::{
    DEFAULT_LIVE_MAX_WAIT_MINUTES, DEFAULT_LIVE_POLL_INTERVAL_SECS, LiveReservation,
    LiveReservationId, LiveReservationStatus, MAX_ACTIVE_LIVE_RESERVATIONS, NewLiveReservation,
};
pub use local_cookies::{LocalBrowserKind, LocalBrowserProfile, discover_local_browsers};
pub use naming::{file_name, task_title, title_of};
pub use netcheck::{NetCheck, NetItem, NetworkReport, default_dht_bootstrap_nodes, fuzz_bencode};
pub use page::{
    MIN_AUTO_ADOPT_FILE_BYTES, Page, PageEvent, PageHost, PagePace, PageSession, StreamMedia,
    Verdict,
};
pub use places::{
    BulkDownloadResult, BulkDownloadSource, BulkDownloadSummary, ContainerPreview, NewPinnedPlace,
    NewRecentPlace, PasteClaimCandidate, PasteResolution, PinnedPlace, PlaceAccountListEntry,
    PlaceAccountRow, PlaceDownloadItem, PlaceIconKind, PlaceTargetKind, PlacesSidebar,
    ProxiedImage, RecentPlace, WorkspaceCapabilities,
};
pub use places_store::RECENT_PLACE_TTL_SECS;
pub use plugins::{
    Accept, AccountMismatchNotice, AccountOffer, Available, BrowseEntryItem, BrowseOutcome,
    DEFAULT_REPOSITORY, Inspection, InstallFrom, OFFICIAL_PLUGIN_MIRROR_BASE, OfferState,
    PluginAccountInfo, PluginAccountState, PluginFlowPhase, PluginFlowSnapshot, PluginInfo,
    PluginOffer, PluginRepo, PluginSource, PluginState, PluginUrlMatch, RepoIndex, RepoPluginMatch,
    SettingValue, SiteChoice, official_plugin_mirror_url, parse_github_repository,
};
pub use postprocess::{
    AutoTriggerRule, MAX_PIPELINE_PRESETS, MAX_PIPELINE_STEPS, NewPipelineJobRequest,
    PROCESSOR_LOSSLESS, PROCESSOR_PLUGIN_PREFIX, PROCESSOR_TRANSCODE, PipelineJob, PipelineJobId,
    PipelineJobStatus, PipelinePreset, PipelineStep, PipelineStepCatalogItem, PipelineStepGroup,
    PostprocessCatalogReport, SavePipelinePreset, TaskPostprocessBinding, builtin_step_catalog,
    default_builtin_presets, is_pipeline_all_lossless, normalize_step_uids,
    validate_pipeline_steps, validate_preset_id,
};
pub use preference::{
    StoredPreference, track_preference, track_preference_multi, track_preference_with_subtitle,
};
pub use proxy_probe::{ProxyLogin, ProxyProbeError, ProxyProtocol, ProxyWanted};
pub use recording::{RecordingLog, RecordingMark, RecordingRun};
pub use schedule::{
    AfterQueueAction, AfterQueueBlockReason, AfterQueueGate, AfterQueueState,
    DEFAULT_POWER_COUNTDOWN_SECS, DownloadSchedule, EffectiveLimits, MAX_SCHEDULE_RULES,
    ScheduleLimit, ScheduleRule, evaluate_after_queue_gate,
};
pub use service::{
    AddOptions, Answer, AppendSubtitles, AppendSubtitlesOutcome, AppendableSubtitleTrack,
    BrowserVideo, CloudPhase, CloudPluginOption, CloudProgress, Downloaded, DuplicateChoice,
    DuplicateOffer, EpisodeResolveTarget, Event, Events, GitHub, Handle, McpCreateOutcome,
    MediaStreamKind, MediaStreamOrigin, MediaWarning, MismatchItem, Offer, OutputEntries,
    OutputPreview, PasteProbeHandle, PasteVideoPreview, PasteVideoProbe, PikPakLogin, PluginConfig,
    Recognized, ReplaceInput, ReplaceOutcome, RequiredTracksCheck, Resolved, Service, Setting,
    Snapshot, Stage, Step, StreamOption, StreamSource, SubmitOutcome, UnconfirmedSource,
    UpdateDownload, WebProgress, can_append_subtitles, default_web_subtitles,
    has_untried_video_episode_candidate, normalize_mcp_url, resolve_required_hls_tracks,
    resolve_required_web_tracks, subtitle_format_label,
};
pub use settings::{
    DhtBootstrapError, DuplicatePolicy, Seeding, Settings, StreamPlayerMode, Theme,
    TrackLanguageError, UpdateMode, normalize_dht_bootstrap_nodes, normalize_track_language_tag,
    normalize_track_languages, parse_dht_bootstrap_text, parse_track_languages_text,
    track_language_matches,
};
/// PikPak 的接口（登录、进度阶段、接口地址等界面要用的类型）。
pub use solen_cloud::pikpak;
pub use solen_plugin as plugin;
pub use store::Store;
pub use stream::{StreamTarget, is_playable_media, is_streamable_media};
pub use task::{
    AccountWait, AccountWaitPrompt, AccountWaitTarget, Ask, ClipRange, ClipSummary, CloudFile,
    CloudProvider, CloudSpec, Expected, FileSpec, Finished, FlvLiveContainer, FlvLiveSegment,
    FlvLiveSpec, HlsSpec, Kind, LiveRecordOptions, LiveStartMode, LiveTailGap, MediaSummary,
    OutputKind, OutputSpec, PageAsk, PendingSpec, Status, SubtitleDelivery, SubtitleOutcome, Task,
    TaskId, TaskProxy, TaskSpec, TorrentSpec, TrackOutcome, UnpreservedItem, WebSpec,
    WebSubtitleSpec,
};
pub use tokio_util::sync::CancellationToken;
pub use toolbox::{ToolboxJob, ToolboxJobId, ToolboxJobKind, ToolboxJobStatus};
pub use torrent::{
    MetadataProgress, SavedTorrent, SeedEnd, TorrentFile, TorrentInfo, TorrentNetwork,
    TorrentPhase, TorrentProgress,
};
pub use transcode::{
    ComponentState, DEFAULT_COMPONENT_MANIFEST_URL, DEFAULT_MIN_FREE_BYTES,
    DEFAULT_TRANSCODE_CONCURRENT, EncoderChoice, FfmpegCapabilities, FfmpegSource, HwAccelKind,
    MAX_TRANSCODE_CONCURRENT, NewTranscodeRequest, TargetVideoCodec, TranscodeConfig,
    TranscodeEngineMode, TranscodeEnvReport, TranscodeError, TranscodeJob, TranscodeJobId,
    TranscodeJobStatus, TranscodePreset,
};
pub use update::{
    INSTALLED_BEFORE_RESTART, MANAGED_BY_FILE, ManagedBy, OFFICIAL_GITHUB_LATEST, OFFICIAL_LIVE_WS,
    OFFICIAL_MIRROR_DL_BASE, OFFICIAL_SITE_RELEASE, Package, Release, Restart, UpdateCheckOutcome,
    UpdateFeed, Version, detect_managed_by, detect_managed_by_in,
    record_failure as record_update_failure, sweep as sweep_update,
    take_failure as take_update_failure,
};
pub use update_live::{LiveUpdateEvent, UpdateSubscription};
pub use video::{
    BatchImportFormat, BatchImportItemStatus, BatchImportPreview, BatchImportPreviewItem,
    CIRCUIT_COOLDOWN_MS, CIRCUIT_FAILURE_THRESHOLD, CatalogPrimaryNode, CatalogSubNode,
    CrossSourceSearchChunk, DEFAULT_INSTANCE_TIMEOUT_MS, FollowUpdateItem, FollowedWork,
    InstanceCatalogMeta, InstanceContractKind, IsolatedFavorite, MergedTorrentItem,
    MergedVideoWork, MergedWorkDetail, NewIsolatedFavorite, NewPluginInstance,
    ParsedBatchCandidate, PluginInstance, ResolvedEpisodePlayable, SearchHistoryItem,
    SourceQueryState, SourceQueryStatus, TorrentFilesResult, TorrentSearchAggregate,
    TorrentSourceHit, UpdatePluginInstance, VIDEO_CATALOG_CACHE_TTL_SECS, VideoBrowseResult,
    VideoCatalogTree, VideoSearchPageResult, VideoSourceLineGroup, VideoUiPrefs, WorkSourceRef,
    build_catalog_tree, build_clean_magnet_uri, collect_episode_names_from_detail,
    compute_work_merge_key, default_display_name_from_url, extract_primary_url_from_fields,
    is_sensitive_field_key, merge_torrent_hits, merge_video_works, normalize_instance_categories,
    normalize_instance_url, normalize_work_title, parse_batch_import_input, primary_text_field_key,
    redact_instance_fields, sanitize_url_for_display, sanitize_video_resolve_headers,
    sort_video_works_by_relevance, validate_instance_fields_against_spec, video_category_kind_code,
    video_search_relevance_score, video_source_key,
};
