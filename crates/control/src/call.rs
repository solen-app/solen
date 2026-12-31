//! 各方法与它们的参数。参数里有认不出的字段时整条不收。

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use solen_app::plugin::Permission;
use solen_app::{InstallFrom, OutputKind};

use crate::rpc::{Fault, Request};

/// 通过鉴权之后能做的。
#[derive(Debug)]
pub enum Call {
    List,
    Get(Id),
    Paste(Paste),
    Add(AddTaskParam),
    SetTaskPostprocess(SetTaskPostprocessParam),
    Choose(Choose),
    AppendSubtitles(AppendSubtitlesParam),
    Act(Act),
    SetHeaders(SetHeaders),
    SetProxy(SetProxy),
    SetExpectedChecksum(SetExpectedChecksum),
    ReplaceSource(ReplaceSource),
    RedownloadUnconfirmed(Id),
    DismissUnconfirmed(Id),
    Reorder(Reorder),
    SetSpeedLimit(SetSpeedLimit),
    SetTaskSchedule(SetTaskSchedule),
    ScheduleStatus,
    SetAfterQueue(SetAfterQueue),
    CancelAfterQueue,
    Diagnose(Id),
    TorrentFiles(Id),
    SetTorrentFiles(SetTorrentFiles),
    SetTorrentOptions(SetTorrentOptions),
    BindCloudPlugin(BindCloudPlugin),
    StreamUrl(StreamUrl),
    CheckNetwork,
    Settings,
    SetSettings(Box<Patch>),
    Plugins,
    PluginRepos,
    AddPluginRepo(PluginRepoParam),
    RemovePluginRepo(PluginRepoParam),
    PluginIndex(PluginIndex),
    PluginIndexes(PluginIndexes),
    InspectPlugin(FromSource),
    InstallPlugin(InstallPlugin),
    UpdatePlugin(UpdatePlugin),
    RollbackPlugin(PluginId),
    CancelPlugin(PluginId),
    SetPluginEnabled(SetPluginEnabled),
    UninstallPlugin(PluginId),
    SetPluginChannel(SetPluginChannel),
    SetPluginAutoUpdate(SetPluginAutoUpdate),
    PluginOptions(PluginSettingKey),
    SetPluginSetting(SetPluginSetting),
    SetPluginSite(SetPluginSite),
    SetPluginDefaultAccount(PluginAccountParam),
    LogoutPluginAccount(PluginAccountParam),
    BrowserStatus,
    BrowserRegister(BrowserRegister),
    BrowserClearCookies(BrowserClearCookies),
    Batches,
    GetBatch(Id),
    BatchPaste(BatchPaste),
    BatchImportPaths(BatchImportPaths),
    RenameBatch(RenameBatch),
    SetBatchPreferences(SetBatchPreferences),
    SetBatchChecked(SetBatchChecked),
    SetBatchItemOverride(SetBatchItemOverride),
    PreviewBatchPlan(Id),
    StartBatch(Id),
    BatchAct(BatchAct),
    BatchRules,
    SaveBatchRule(SaveBatchRule),
    DeleteBatchRule(Id),
    ExportDiagnostics(ExportDiagnostics),
    WorkspaceCapabilities,
    PasteInspect(PasteInspect),
    PlacesSidebar,
    PinPlace(PinPlace),
    UnpinPlace(Id),
    RecordRecentPlace(RecordRecentPlace),
    PinRecentPlace(Id),
    StorageRoots(StorageRootsParam),
    StorageList(StorageListParam),
    StorageResolve(StorageResolveParam),
    GenericList(GenericListParam),
    GenericSearch(GenericSearchParam),
    BulkPrepare(BulkPrepareParam),
    BulkConfirm(BulkConfirmParam),
    BulkCancel(BulkCancelParam),
    ToolboxProbe(ToolboxProbeParam),
    ToolboxKeyframe(ToolboxKeyframeParam),
    ToolboxCheck(ToolboxCheckParam),
    ToolboxStart(ToolboxStartParam),
    ToolboxCancel(ToolboxJobIdParam),
    ToolboxGet(ToolboxJobIdParam),
    ToolboxList,
    ListAppendableSubtitles(Id),
    TranscodeStatus,
    TranscodeConfigure(TranscodeConfigureParam),
    TranscodeProbeEnv,
    TranscodeRollbackComponent,
    TranscodeUninstallComponent,
    TranscodeEnqueue(TranscodeEnqueueParam),
    TranscodeRetry(Id),
    TranscodeCancel(Id),
    TranscodeRemove(Id),
    TranscodeGet(Id),
    TranscodeList,
    TranscodeClearFinished,
    LiveReservationCreate(LiveReservationCreateParam),
    LiveReservationProbeNow(Id),
    LiveReservationCancel(Id),
    LiveReservationRemove(Id),
    LiveReservationGet(Id),
    LiveReservationList,
    PostprocessPresets,
    PostprocessSavePreset(PostprocessSavePresetParam),
    PostprocessDeletePreset(PostprocessPresetIdParam),
    PostprocessEnqueue(PostprocessEnqueueParam),
    PostprocessCancel(Id),
    PostprocessRetry(Id),
    PostprocessRemove(Id),
    PostprocessGet(Id),
    PostprocessList,
    PostprocessClearFinished,
    Info,
    Quit(Quit),
    DiskAccessGuide(DiskAccessGuide),
    Navigate(WindowNavigate),
}

impl Call {
    pub fn parse(request: Request) -> Result<Call, Fault> {
        let params = request.params;
        Ok(match request.method.as_str() {
            "tasks.list" => read::<Nothing>(params).map(|_| Call::List)?,
            "tasks.get" => Call::Get(read(params)?),
            "tasks.paste" => Call::Paste(read(params)?),
            "tasks.add" => Call::Add(read(params)?),
            "tasks.setPostprocess" => Call::SetTaskPostprocess(read(params)?),
            "tasks.choose" => Call::Choose(read(params)?),
            "tasks.listAppendableSubtitles" => Call::ListAppendableSubtitles(read(params)?),
            "tasks.appendSubtitles" => Call::AppendSubtitles(read(params)?),
            "tasks.act" => Call::Act(read(params)?),
            "tasks.setHeaders" => Call::SetHeaders(read(params)?),
            "tasks.setProxy" => Call::SetProxy(read(params)?),
            "tasks.setExpectedChecksum" => Call::SetExpectedChecksum(read(params)?),
            "tasks.replaceSource" => Call::ReplaceSource(read(params)?),
            "tasks.redownloadUnconfirmed" => Call::RedownloadUnconfirmed(read(params)?),
            "tasks.dismissUnconfirmed" => Call::DismissUnconfirmed(read(params)?),
            "tasks.reorder" => Call::Reorder(read(params)?),
            "tasks.setSpeedLimit" => Call::SetSpeedLimit(read(params)?),
            "tasks.setSchedule" => Call::SetTaskSchedule(read(params)?),
            "schedule.status" => read::<Nothing>(params).map(|_| Call::ScheduleStatus)?,
            "schedule.setAfterQueue" => Call::SetAfterQueue(read(params)?),
            "schedule.cancelAfterQueue" => {
                read::<Nothing>(params).map(|_| Call::CancelAfterQueue)?
            }
            "tasks.diagnose" => Call::Diagnose(read(params)?),
            "tasks.torrentFiles" => Call::TorrentFiles(read(params)?),
            "tasks.setTorrentFiles" => Call::SetTorrentFiles(read(params)?),
            "tasks.setTorrentOptions" => Call::SetTorrentOptions(read(params)?),
            "tasks.bindCloudPlugin" => Call::BindCloudPlugin(read(params)?),
            "tasks.streamUrl" => Call::StreamUrl(read(params)?),
            "bt.checkNetwork" => read::<Nothing>(params).map(|_| Call::CheckNetwork)?,
            "settings.get" => read::<Nothing>(params).map(|_| Call::Settings)?,
            "settings.set" => Call::SetSettings(read(params)?),
            "plugins.list" => read::<Nothing>(params).map(|_| Call::Plugins)?,
            "plugins.repos" => read::<Nothing>(params).map(|_| Call::PluginRepos)?,
            "plugins.addRepo" => Call::AddPluginRepo(read(params)?),
            "plugins.removeRepo" => Call::RemovePluginRepo(read(params)?),
            "plugins.index" => Call::PluginIndex(read(params)?),
            "plugins.indexes" => Call::PluginIndexes(read(params)?),
            "plugins.inspect" => Call::InspectPlugin(read(params)?),
            "plugins.install" => Call::InstallPlugin(read(params)?),
            "plugins.update" => Call::UpdatePlugin(read(params)?),
            "plugins.rollback" => Call::RollbackPlugin(read(params)?),
            "plugins.cancel" => Call::CancelPlugin(read(params)?),
            "plugins.setEnabled" => Call::SetPluginEnabled(read(params)?),
            "plugins.uninstall" => Call::UninstallPlugin(read(params)?),
            "plugins.setChannel" => Call::SetPluginChannel(read(params)?),
            "plugins.setAutoUpdate" => Call::SetPluginAutoUpdate(read(params)?),
            "plugins.options" => Call::PluginOptions(read(params)?),
            "plugins.setSetting" => Call::SetPluginSetting(read(params)?),
            "plugins.setSite" => Call::SetPluginSite(read(params)?),
            "plugins.setDefaultAccount" => Call::SetPluginDefaultAccount(read(params)?),
            "plugins.logout" => Call::LogoutPluginAccount(read(params)?),
            "browser.status" => read::<Nothing>(params).map(|_| Call::BrowserStatus)?,
            "browser.register" => Call::BrowserRegister(read(params)?),
            "browser.clearCookies" => Call::BrowserClearCookies(read(params)?),
            "batches.list" => read::<Nothing>(params).map(|_| Call::Batches)?,
            "batches.get" => Call::GetBatch(read(params)?),
            "batches.paste" => Call::BatchPaste(read(params)?),
            "batches.importPaths" => Call::BatchImportPaths(read(params)?),
            "batches.rename" => Call::RenameBatch(read(params)?),
            "batches.setPreferences" => Call::SetBatchPreferences(read(params)?),
            "batches.setChecked" => Call::SetBatchChecked(read(params)?),
            "batches.setItemOverride" => Call::SetBatchItemOverride(read(params)?),
            "batches.previewPlan" => Call::PreviewBatchPlan(read(params)?),
            "batches.start" => Call::StartBatch(read(params)?),
            "batches.act" => Call::BatchAct(read(params)?),
            "batchRules.list" => read::<Nothing>(params).map(|_| Call::BatchRules)?,
            "batchRules.save" => Call::SaveBatchRule(read(params)?),
            "batchRules.delete" => Call::DeleteBatchRule(read(params)?),
            "diagnostics.export" => Call::ExportDiagnostics(read(params)?),
            "workspace.capabilities" => {
                read::<Nothing>(params).map(|_| Call::WorkspaceCapabilities)?
            }
            "paste.inspect" => Call::PasteInspect(read(params)?),
            "places.sidebar" => read::<Nothing>(params).map(|_| Call::PlacesSidebar)?,
            "places.pin" => Call::PinPlace(read(params)?),
            "places.unpin" => Call::UnpinPlace(read(params)?),
            "places.recordRecent" => Call::RecordRecentPlace(read(params)?),
            "places.pinRecent" => Call::PinRecentPlace(read(params)?),
            "places.storageRoots" => Call::StorageRoots(read(params)?),
            "places.storageList" => Call::StorageList(read(params)?),
            "places.storageResolve" => Call::StorageResolve(read(params)?),
            "places.genericList" => Call::GenericList(read(params)?),
            "places.genericSearch" => Call::GenericSearch(read(params)?),
            "places.bulkPrepare" => Call::BulkPrepare(read(params)?),
            "places.bulkConfirm" => Call::BulkConfirm(read(params)?),
            "places.bulkCancel" => Call::BulkCancel(read(params)?),
            "toolbox.probe" => Call::ToolboxProbe(read(params)?),
            "toolbox.keyframe" => Call::ToolboxKeyframe(read(params)?),
            "toolbox.check" => Call::ToolboxCheck(read(params)?),
            "toolbox.start" => Call::ToolboxStart(read(params)?),
            "toolbox.cancel" => Call::ToolboxCancel(read(params)?),
            "toolbox.get" => Call::ToolboxGet(read(params)?),
            "toolbox.list" => read::<Nothing>(params).map(|_| Call::ToolboxList)?,
            "transcode.status" => read::<Nothing>(params).map(|_| Call::TranscodeStatus)?,
            "transcode.configure" => Call::TranscodeConfigure(read(params)?),
            "transcode.probeEnv" => read::<Nothing>(params).map(|_| Call::TranscodeProbeEnv)?,
            "transcode.rollbackComponent" => {
                read::<Nothing>(params).map(|_| Call::TranscodeRollbackComponent)?
            }
            "transcode.uninstallComponent" => {
                read::<Nothing>(params).map(|_| Call::TranscodeUninstallComponent)?
            }
            "transcode.enqueue" => Call::TranscodeEnqueue(read(params)?),
            "transcode.retry" => Call::TranscodeRetry(read(params)?),
            "transcode.cancel" => Call::TranscodeCancel(read(params)?),
            "transcode.remove" => Call::TranscodeRemove(read(params)?),
            "transcode.get" => Call::TranscodeGet(read(params)?),
            "transcode.list" => read::<Nothing>(params).map(|_| Call::TranscodeList)?,
            "transcode.clearFinished" => {
                read::<Nothing>(params).map(|_| Call::TranscodeClearFinished)?
            }
            "liveReservation.create" => Call::LiveReservationCreate(read(params)?),
            "liveReservation.probeNow" => Call::LiveReservationProbeNow(read(params)?),
            "liveReservation.cancel" => Call::LiveReservationCancel(read(params)?),
            "liveReservation.remove" => Call::LiveReservationRemove(read(params)?),
            "liveReservation.get" => Call::LiveReservationGet(read(params)?),
            "liveReservation.list" => read::<Nothing>(params).map(|_| Call::LiveReservationList)?,
            "postprocess.presets" => read::<Nothing>(params).map(|_| Call::PostprocessPresets)?,
            "postprocess.savePreset" => Call::PostprocessSavePreset(read(params)?),
            "postprocess.deletePreset" => Call::PostprocessDeletePreset(read(params)?),
            "postprocess.enqueue" => Call::PostprocessEnqueue(read(params)?),
            "postprocess.cancel" => Call::PostprocessCancel(read(params)?),
            "postprocess.retry" => Call::PostprocessRetry(read(params)?),
            "postprocess.remove" => Call::PostprocessRemove(read(params)?),
            "postprocess.get" => Call::PostprocessGet(read(params)?),
            "postprocess.list" => read::<Nothing>(params).map(|_| Call::PostprocessList)?,
            "postprocess.clearFinished" => {
                read::<Nothing>(params).map(|_| Call::PostprocessClearFinished)?
            }
            "app.info" => read::<Nothing>(params).map(|_| Call::Info)?,
            "app.quit" => Call::Quit(read(params)?),
            "app.diskAccessGuide" => Call::DiskAccessGuide(read(params)?),
            "app.navigate" => Call::Navigate(read(params)?),
            method => return Err(Fault::unknown_method(method)),
        })
    }
}

/// 照 `params` 读出参数。
pub fn read<T: DeserializeOwned>(params: Value) -> Result<T, Fault> {
    serde_json::from_value(params).map_err(|error| Fault::invalid_params(error.to_string()))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Nothing {}

/// `auth`：连上后的第一条。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    pub token: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Id {
    pub id: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetTorrentFiles {
    pub id: i64,
    pub wanted: Vec<i32>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetTorrentOptions {
    pub id: i64,
    pub sequential: Option<bool>,
    pub prioritize_first_last: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StreamUrl {
    pub id: i64,
    pub file_index: Option<i32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Paste {
    pub text: String,
    pub proxy: Option<String>,
    /// 绝对路径；不写时为设置里的保存目录
    pub folder: Option<PathBuf>,
    /// 可选：指定下载后处理预设 ID（`"auto"` 跟随自动规则，`"none"` 不做后处理）
    #[serde(default, alias = "postprocessPreset")]
    pub postprocess_preset: Option<String>,
    /// 可选：显式指定下载后处理步骤链（与 `postprocess_preset` 互斥）
    #[serde(default)]
    pub postprocess: Option<Vec<solen_app::PipelineStep>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddTaskParam {
    pub url: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub folder: Option<PathBuf>,
    pub proxy: Option<String>,
    pub filename: Option<String>,
    #[serde(default, alias = "postprocessPreset")]
    pub postprocess_preset: Option<String>,
    #[serde(default)]
    pub postprocess: Option<Vec<solen_app::PipelineStep>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetTaskPostprocessParam {
    pub id: i64,
    #[serde(default, alias = "postprocessPreset")]
    pub postprocess_preset: Option<String>,
    #[serde(default)]
    pub postprocess: Option<Vec<solen_app::PipelineStep>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PostprocessSavePresetParam {
    pub preset: solen_app::SavePipelinePreset,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostprocessPresetIdParam {
    pub id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PostprocessEnqueueParam {
    #[serde(default, alias = "task_id", alias = "sourceTaskId")]
    pub task_id: Option<i64>,
    #[serde(default, alias = "source_path", alias = "path")]
    pub source_path: Option<PathBuf>,
    #[serde(default, alias = "preset_id")]
    pub preset_id: Option<String>,
    #[serde(default, alias = "preset_name")]
    pub preset_name: Option<String>,
    #[serde(default, alias = "postprocess")]
    pub steps: Option<Vec<solen_app::PipelineStep>>,
    #[serde(default, alias = "output_dir")]
    pub output_dir: Option<PathBuf>,
    #[serde(default)]
    pub conflict: solen_app::toolbox::ConflictPolicy,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppendSubtitlesParam {
    pub id: i64,
    pub subtitles: Vec<usize>,
    #[serde(default = "default_sidecar_srt")]
    pub delivery: SubtitleDeliveryParam,
}

fn default_sidecar_srt() -> SubtitleDeliveryParam {
    SubtitleDeliveryParam::Srt
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Choose {
    pub id: i64,
    pub answer: Answer,
}

/// 对可选项的选择，同 [`solen_app::Answer`]；`folder` 不写时为建任务时给的。
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Answer {
    Hls {
        /// 可选项里变体的 `index`；不写时为按偏好选中的那一档
        variant: Option<usize>,
        /// 可选项里单条音轨的 `index`；不写时为默认的（与 `audios` 互斥）
        audio: Option<usize>,
        /// 可选项里多条音轨的 `index` 列表（空列表表示不要音轨；与 `audio` 互斥）
        audios: Option<Vec<usize>>,
        /// 可选项里单条字幕轨的 `index`；不写时不下载字幕（与 `subtitles` 互斥）
        subtitle: Option<usize>,
        /// 可选项里多条字幕轨的 `index` 列表（与 `subtitle` 互斥）
        subtitles: Option<Vec<usize>>,
        /// 字幕输出方式：`embed`（内封，默认）、`srt`（外挂 `.srt`）或 `both`（内封 + 外挂 `.srt`）
        #[serde(default, rename = "subtitleDelivery")]
        subtitle_delivery: SubtitleDeliveryParam,
        #[serde(default)]
        output: Output,
        /// 只要音频（原音轨无损提取为 `.m4a` 或 `.mka`）；不能与 `hls` / `both` 同用
        #[serde(default, rename = "audioOnly")]
        audio_only: bool,
        /// 点播时间段裁切起点（毫秒，从播放列表开头算起）
        #[serde(default, rename = "clipStartMs")]
        clip_start_ms: Option<u64>,
        /// 点播时间段裁切终点（毫秒，不含终点；不写时裁至结尾）
        #[serde(default, rename = "clipEndMs")]
        clip_end_ms: Option<u64>,
        /// 直播录制起点模式：`live-edge`（当前实时，默认）、`window-start`（可用滑窗最早起点）或 `from-end`（回看指定秒数）
        #[serde(default, rename = "liveStart")]
        live_start: Option<LiveStartParam>,
        /// 当 `liveStart` 为 `from-end` 时指定回看秒数（须 > 0）
        #[serde(default, rename = "liveFromEndSecs")]
        live_from_end_secs: Option<u64>,
        /// 直播最大录制时长（秒，须 > 0；配合 `window-start` 实现「只下当前滑窗」且跨重启续录）
        #[serde(default, rename = "liveMaxDurationSecs")]
        live_max_duration_secs: Option<u64>,
        folder: Option<PathBuf>,
        name: Option<String>,
    },
    FlvLive {
        #[serde(default)]
        container: FlvContainerParam,
        #[serde(default, rename = "maxDurationSecs")]
        max_duration_secs: Option<u64>,
        folder: Option<PathBuf>,
        name: Option<String>,
    },
    Web {
        choice: usize,
        /// 可选封装格式覆盖：`original`、`mp4` 或 `mkv`
        container: Option<WebContainer>,
        /// 选中的字幕轨下标列表（省略时为空）
        #[serde(default)]
        subtitles: Vec<usize>,
        /// 字幕交付方式（`embed` / `srt` / `both`，省略时默认 `embed`）
        #[serde(default, rename = "subtitleDelivery")]
        subtitle_delivery: Option<SubtitleDeliveryParam>,
        folder: Option<PathBuf>,
        name: Option<String>,
    },
    Paired {
        #[serde(default)]
        container: WebContainer,
        folder: Option<PathBuf>,
        name: Option<String>,
    },
    Files {
        wanted: Vec<i32>,
        folder: Option<PathBuf>,
        name: Option<String>,
    },
    File {
        folder: Option<PathBuf>,
        name: Option<String>,
    },
    Tracks {
        index: usize,
        audio: Option<usize>,
    },
    Stream {
        index: usize,
    },
    OpenPage {},
    FindPlugin {},
    BackToStreams {},
    Found {},
    Install {},
    SkipInstall {},
    LoggedIn {},
    SkipLogin {},
    Duplicate {
        mode: DuplicateMode,
        name: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DuplicateMode {
    AutoNumber,
    Overwrite,
    Rename,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Output {
    #[default]
    Mp4,
    #[serde(alias = "matroska")]
    Mkv,
    Hls,
    Both,
}

impl From<Output> for OutputKind {
    fn from(output: Output) -> OutputKind {
        match output {
            Output::Mp4 => OutputKind::Mp4,
            Output::Mkv => OutputKind::Matroska,
            Output::Hls => OutputKind::Hls,
            Output::Both => OutputKind::Both,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SubtitleDeliveryParam {
    #[default]
    Embed,
    Srt,
    Both,
}

impl From<SubtitleDeliveryParam> for solen_app::SubtitleDelivery {
    fn from(value: SubtitleDeliveryParam) -> Self {
        match value {
            SubtitleDeliveryParam::Embed => Self::Embed,
            SubtitleDeliveryParam::Srt => Self::SidecarSrt,
            SubtitleDeliveryParam::Both => Self::Both,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LiveStartParam {
    LiveEdge,
    WindowStart,
    FromEnd,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FlvContainerParam {
    #[default]
    Mp4,
    Mkv,
}

impl From<FlvContainerParam> for solen_app::FlvLiveContainer {
    fn from(value: FlvContainerParam) -> Self {
        match value {
            FlvContainerParam::Mp4 => Self::Mp4,
            FlvContainerParam::Mkv => Self::Matroska,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WebContainer {
    Original,
    #[default]
    Mp4,
    #[serde(alias = "matroska")]
    Mkv,
}

impl From<WebContainer> for solen_app::web::Container {
    fn from(value: WebContainer) -> Self {
        match value {
            WebContainer::Original => Self::Original,
            WebContainer::Mp4 => Self::Mp4,
            WebContainer::Mkv => Self::Matroska,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Act {
    pub id: i64,
    pub action: Action,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    Pause,
    Resume,
    InstallPlugin,
    Stop,
    Discard,
    Forget,
    DeleteFiles,
    Seed,
    StopSeeding,
    WriteRecorded,
    SwitchToHls,
    SwitchToMatroska,
    RequestExtensionCookies,
    Offload,
    OpenPage,
    StartNow,
    MoveToFront,
    Reannounce,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reorder {
    pub id: i64,
    pub before: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetSpeedLimit {
    pub id: i64,
    /// 字节每秒；null 为不限（必填字段，不能省略）
    #[serde(deserialize_with = "deserialize_required_nullable_u64")]
    pub limit: Option<NonZeroU64>,
}

fn deserialize_required_nullable_u64<'de, D>(
    deserializer: D,
) -> Result<Option<NonZeroU64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<NonZeroU64>::deserialize(deserializer)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetTaskSchedule {
    pub id: i64,
    /// 预约开始的 Unix 秒数；null 表示清除定时
    #[serde(default)]
    pub start_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetAfterQueue {
    pub action: solen_app::AfterQueueAction,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetProxy {
    pub id: i64,
    pub proxy: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetHeaders {
    pub id: i64,
    /// 各为名与值
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetExpectedChecksum {
    pub id: i64,
    pub expected_checksum: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BindCloudPlugin {
    pub id: i64,
    pub plugin_id: String,
    #[serde(default)]
    pub account_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaceSource {
    pub id: i64,
    pub source: ReplaceSourceParam,
    #[serde(default, rename = "strictFull")]
    pub strict_full: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ReplaceSourceParam {
    SourcePage {},
    Plugin {},
    Paste { text: String },
}

/// 要改的设置；没写的不动。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Patch {
    pub folder: Option<PathBuf>,
    /// `system`、`direct` 或代理地址
    pub proxy: Option<String>,
    pub theme: Option<Theme>,
    #[serde(default, deserialize_with = "present")]
    pub language: Option<String>,
    pub seeding: Option<Seeding>,
    /// 字节每秒；null 为不限
    #[serde(default, deserialize_with = "present")]
    pub upload_limit: Option<Option<NonZeroU32>>,
    /// SOCKS5 代理的地址；null 为直连
    #[serde(default, deserialize_with = "present")]
    pub torrent_proxy: Option<Option<String>>,
    /// BT 监听端口（1024–65535）；null 表示重新随机挑选
    #[serde(default, deserialize_with = "present")]
    pub torrent_port: Option<Option<u16>>,
    /// 自定义 DHT 引导节点列表（空数组恢复默认）
    pub dht_bootstrap_nodes: Option<Vec<String>>,
    pub check_updates: Option<bool>,
    pub update_mode: Option<UpdateMode>,
    pub web_preference: Option<Preference>,
    /// 画质短边上限，像素；null 为不限
    #[serde(default, deserialize_with = "present")]
    pub max_height: Option<Option<NonZeroU32>>,
    pub confirm_before_start: Option<bool>,
    pub web_pages: Option<u8>,
    pub max_concurrent: Option<u8>,
    /// 全局下载限速，字节每秒；null 为不限
    #[serde(default, deserialize_with = "present")]
    pub download_limit: Option<Option<NonZeroU64>>,
    pub categorize: Option<bool>,
    pub categories: Option<BTreeMap<String, CategoryRulePatch>>,
    pub on_duplicate: Option<DuplicatePolicy>,
    pub checksum: Option<ChecksumMode>,
    pub clipboard_monitor: Option<bool>,
    pub system_notifications: Option<bool>,
    pub browser: Option<BrowserPatch>,
    pub schedule: Option<solen_app::DownloadSchedule>,
    pub aria2_enabled: Option<bool>,
    pub aria2_port: Option<std::num::NonZeroU16>,
    pub mcp_enabled: Option<bool>,
    pub mcp_port: Option<std::num::NonZeroU16>,
    pub mcp_allow_query: Option<bool>,
    pub mcp_allow_search: Option<bool>,
    pub mcp_allow_create: Option<bool>,
    pub mcp_allow_lan: Option<bool>,
    pub stream_player: Option<StreamPlayerMode>,
    pub required_audio_languages: Option<Vec<String>>,
    pub required_subtitle_languages: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrowserPatch {
    pub auto_takeover: Option<bool>,
    pub min_size_bytes: Option<u64>,
    pub extensions: Option<Vec<String>>,
    pub excluded_sites: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserRegister {
    /// 指定浏览器（`chrome` / `edge` / `firefox`）；省略或为 null 时为全部已安装浏览器重新注册
    #[serde(default)]
    pub browser: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserClearCookies {
    /// 指定站点（注册域或精确源）；省略或为 null 时清除当前会话全部内存扩展 Cookie
    #[serde(default)]
    pub site: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CategoryRulePatch {
    pub extensions: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    pub folder: Option<Option<PathBuf>>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateMode {
    AutoPrepare,
    NotifyOnly,
    Manual,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StreamPlayerMode {
    #[serde(rename = "builtin")]
    BuiltIn,
    External,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DuplicatePolicy {
    AutoNumber,
    Ask,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChecksumMode {
    Sha256,
    #[serde(rename = "sha256-md5")]
    Sha256AndMd5,
    Off,
}

/// 写了的字段，null 也算写了。
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Theme {
    Eclipse,
    BloodMoon,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Preference {
    Compatible,
    Quality,
}

/// 做种：`off`，或到哪个条件停（都不写时一直做到手动停）。
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Seeding {
    Off {},
    Until {
        ratio_percent: Option<NonZeroU32>,
        minutes: Option<NonZeroU32>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Quit {
    /// 有任务在运行时也退出，它们暂停、下次打开后可继续
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginRepoParam {
    pub repository: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginIndex {
    #[serde(default)]
    pub refresh: bool,
    #[serde(default)]
    pub repository: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginIndexes {
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum FromSource {
    Repo {
        #[serde(default)]
        repository: Option<String>,
        id: String,
        channel: Option<String>,
    },
    Github {
        repository: String,
        tag: String,
        #[serde(default)]
        path: String,
    },
    Local {
        dir: PathBuf,
    },
}

impl From<FromSource> for InstallFrom {
    fn from(from: FromSource) -> InstallFrom {
        match from {
            FromSource::Repo {
                repository,
                id,
                channel,
            } => InstallFrom::Repo {
                repository,
                id,
                channel,
            },
            FromSource::Github {
                repository,
                tag,
                path,
            } => InstallFrom::GitHub {
                repository,
                tag,
                path,
            },
            FromSource::Local { dir } => InstallFrom::Local(dir),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallPlugin {
    pub id: String,
    pub from: FromSource,
    #[serde(default)]
    pub permissions: Vec<Permission>,
    #[serde(default)]
    pub sites: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdatePlugin {
    pub id: String,
    #[serde(default)]
    pub permissions: Vec<Permission>,
    #[serde(default)]
    pub sites: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginId {
    pub id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetPluginEnabled {
    pub id: String,
    pub enabled: bool,
    #[serde(default)]
    pub sites: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetPluginChannel {
    pub id: String,
    pub channel: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetPluginAutoUpdate {
    pub id: String,
    pub auto_update: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginSettingKey {
    pub id: String,
    pub key: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetPluginSetting {
    pub id: String,
    pub key: String,
    pub value: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetPluginSite {
    pub host: String,
    pub plugin: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginAccountParam {
    pub id: String,
    pub account_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BatchPaste {
    pub text: String,
    pub title: Option<String>,
    pub folder: Option<PathBuf>,
    #[serde(default)]
    pub preview_mixed: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BatchImportPaths {
    pub paths: Vec<PathBuf>,
    pub title: Option<String>,
    pub folder: Option<PathBuf>,
    #[serde(default)]
    pub preview_mixed: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenameBatch {
    pub id: i64,
    pub title: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetBatchPreferences {
    pub id: i64,
    #[serde(default, deserialize_with = "present")]
    pub max_height: Option<Option<NonZeroU32>>,
    pub web_preference: Option<Preference>,
    pub audio_only: Option<bool>,
    pub folder: Option<PathBuf>,
    pub auto_categorize: Option<bool>,
    pub naming_template: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetBatchChecked {
    pub id: i64,
    pub item_ids: Vec<i64>,
    pub checked: bool,
}

/// 单条画质上限覆盖值：`"inherit"` 恢复跟随批次，`null` 覆盖为不限，正整数覆盖为指定短边上限。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemMaxHeightPatch {
    Inherit,
    Unlimited,
    Cap(NonZeroU32),
}

impl<'de> Deserialize<'de> for ItemMaxHeightPatch {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Option::<Value>::deserialize(deserializer)?;
        match v {
            None | Some(Value::Null) => Ok(ItemMaxHeightPatch::Unlimited),
            Some(Value::String(s)) if s == "inherit" => Ok(ItemMaxHeightPatch::Inherit),
            Some(Value::Number(n)) => {
                let raw = n.as_u64().ok_or_else(|| {
                    serde::de::Error::custom(
                        "maxHeight must be a positive integer, null, or \"inherit\"",
                    )
                })?;
                let u = u32::try_from(raw)
                    .ok()
                    .and_then(NonZeroU32::new)
                    .ok_or_else(|| {
                        serde::de::Error::custom(
                            "maxHeight must be a positive integer, null, or \"inherit\"",
                        )
                    })?;
                Ok(ItemMaxHeightPatch::Cap(u))
            }
            _ => Err(serde::de::Error::custom(
                "maxHeight must be a positive integer, null, or \"inherit\"",
            )),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetBatchItemOverride {
    pub id: i64,
    pub item_id: i64,
    #[serde(default, deserialize_with = "present")]
    pub max_height: Option<ItemMaxHeightPatch>,
    #[serde(default, deserialize_with = "present")]
    pub audio_only: Option<Option<bool>>,
    #[serde(default, deserialize_with = "present")]
    pub custom_name: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub subfolder: Option<Option<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SaveBatchRule {
    pub id: Option<i64>,
    pub name: String,
    pub host: Option<String>,
    pub media_kind: Option<solen_app::BatchMediaKind>,
    pub extension: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub max_height: Option<ItemMaxHeightPatch>,
    pub web_preference: Option<Preference>,
    pub audio_only: Option<bool>,
    pub subfolder: Option<String>,
    pub auto_categorize: Option<bool>,
    pub naming_template: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BatchAct {
    pub id: i64,
    pub action: BatchAction,
    pub failure_kind: Option<String>,
    pub curl: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BatchAction {
    Pause,
    Resume,
    MoveToFront,
    RetryFailed,
    InstallPlugin,
    ApplyCurl,
    DiscardFailedGroup,
    Discard,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExportDiagnostics {
    pub path: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiskAccessGuide {
    #[serde(default)]
    pub action: DiskAccessGuideOp,
    pub task_id: Option<i64>,
    pub open_system_settings: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiskAccessGuideOp {
    #[default]
    Status,
    Open,
    Close,
    Recheck,
    SwitchToLogin,
    Relaunch,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WindowNavigate {
    pub section: Option<String>,
    pub video_instances_modal: Option<bool>,
    pub video_instances_tab: Option<String>,
    pub video_work_tab: Option<String>,
    pub video_source: Option<String>,
    pub video_category: Option<String>,
    pub video_search: Option<String>,
    pub video_batch_mode: Option<bool>,
    pub video_show_adult: Option<bool>,
    pub video_source_dropdown: Option<bool>,
    pub video_flat_categories: Option<bool>,
    pub video_scroll_y: Option<f32>,
    pub locale: Option<String>,
    pub plugin_id: Option<String>,
    pub account_id: Option<String>,
    pub cmdk_open: Option<bool>,
    pub cmdk_query: Option<String>,
    pub plugins_open: Option<bool>,
    #[serde(default)]
    pub places_category: bool,
    pub toolbox_open: Option<bool>,
    pub toolbox_path: Option<PathBuf>,
    pub task_id: Option<i64>,
    pub live_reservation_id: Option<i64>,
    pub home: Option<bool>,
    pub popover: Option<String>,
    pub clip_open: Option<bool>,
    pub clip_start: Option<String>,
    pub clip_end: Option<String>,
    pub append_subtitles_open: Option<bool>,
    pub width: Option<f32>,
    pub height: Option<f32>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolboxProbeParam {
    pub path: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolboxKeyframeParam {
    pub path: PathBuf,
    pub start_ms: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolboxCheckParam {
    pub request: solen_app::toolbox::RemuxRequest,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolboxStartParam {
    pub request: solen_app::toolbox::ToolboxRequest,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolboxJobIdParam {
    pub id: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TranscodeConfigureParam {
    pub config: solen_app::TranscodeConfig,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TranscodeEnqueueParam {
    pub request: solen_app::NewTranscodeRequest,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LiveReservationCreateParam {
    pub request: solen_app::NewLiveReservation,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PasteInspect {
    pub text: String,
    pub plugin_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PinPlace {
    pub plugin_id: String,
    pub account_id: Option<String>,
    pub target_kind: String,
    pub root: Option<String>,
    pub path_or_target: String,
    pub title: String,
    pub subtitle: Option<String>,
    #[serde(default)]
    pub icon_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordRecentPlace {
    pub plugin_id: String,
    pub target_kind: String,
    pub root: Option<String>,
    pub path_or_target: String,
    pub title: String,
    pub subtitle: Option<String>,
    #[serde(default)]
    pub icon_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StorageRootsParam {
    pub plugin_id: String,
    pub account_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StorageListParam {
    pub plugin_id: String,
    pub account_id: Option<String>,
    pub root: String,
    pub path: String,
    pub cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StorageResolveParam {
    pub plugin_id: String,
    pub account_id: Option<String>,
    pub root: String,
    pub path: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GenericListParam {
    pub plugin_id: String,
    pub account_id: Option<String>,
    pub target: String,
    #[serde(default)]
    pub tab: Option<String>,
    #[serde(default)]
    pub filters: std::collections::BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub sort: Option<String>,
    pub cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GenericSearchParam {
    pub plugin_id: String,
    pub account_id: Option<String>,
    pub q: String,
    #[serde(default)]
    pub filters: BTreeMap<String, Value>,
    pub cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum BulkSourceParam {
    StorageFolder {
        #[serde(rename = "pluginId")]
        plugin_id: String,
        #[serde(rename = "accountId")]
        account_id: Option<String>,
        root: String,
        path: String,
    },
    GenericTarget {
        #[serde(rename = "pluginId")]
        plugin_id: String,
        #[serde(rename = "accountId")]
        account_id: Option<String>,
        target: String,
        #[serde(default)]
        tab: Option<String>,
        #[serde(default)]
        filters: std::collections::BTreeMap<String, serde_json::Value>,
        #[serde(default)]
        sort: Option<String>,
    },
    GenericSearch {
        #[serde(rename = "pluginId")]
        plugin_id: String,
        #[serde(rename = "accountId")]
        account_id: Option<String>,
        q: String,
        #[serde(default)]
        filters: BTreeMap<String, Value>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BulkPrepareParam {
    pub source: BulkSourceParam,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BulkConfirmParam {
    pub plan_id: String,
    pub folder: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BulkCancelParam {
    pub plan_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_speed_limit_requires_explicit_limit_field() {
        let missing = serde_json::from_str::<SetSpeedLimit>(r#"{"id": 1}"#);
        assert!(missing.is_err());

        let cleared: SetSpeedLimit =
            serde_json::from_str(r#"{"id": 1, "limit": null}"#).expect("null 表示解除限速");
        assert_eq!(cleared.id, 1);
        assert_eq!(cleared.limit, None);

        let capped: SetSpeedLimit =
            serde_json::from_str(r#"{"id": 2, "limit": 5000000}"#).expect("正数限速");
        assert_eq!(capped.id, 2);
        assert_eq!(capped.limit, NonZeroU64::new(5_000_000));
    }

    #[test]
    fn tasks_act_rejects_local_shell_open_action() {
        assert!(serde_json::from_str::<Act>(r#"{"id": 1, "action": "open"}"#).is_err());
        assert!(serde_json::from_str::<Act>(r#"{"id": 1, "action": "play"}"#).is_err());
        assert!(serde_json::from_str::<Act>(r#"{"id": 1, "action": "reveal"}"#).is_err());
    }
}
