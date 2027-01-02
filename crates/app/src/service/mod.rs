//! 任务服务：持有核心的 [`Engine`] 与它的 tokio 运行时，按存储里的任务开始、暂停、继续、停止与放弃，把节流后的
//! 进度与结束状态经事件通道交给界面。
//!
//! 服务在运行时里起的任务 panic 即不变量被破坏，服务不兜：由应用决定（桌面应用直接中止进程），存储里还标着运行中的
//! 任务下次打开时按暂停处理。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use hs_m3u8_core::hls::Preference;
use hs_m3u8_core::remux::Shape;
use hs_m3u8_core::{
    CancellationToken, Engine, FileOutput, FileOutputOptions, FileProgress, FileRequest, Job,
    JobControl, JobRequest, Leftover, LeftoverKind, Output, OutputOptions, Progress, Proxy, Saved,
    Source, Stage as JobStage, Unsettled, Url, check_option_header,
};
use rusqlite::Transaction;
use tokio::runtime::Runtime;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};

mod batches;
mod cloud;
pub(crate) mod hooks;
mod in_page;
mod login;
mod output;
mod pages;
mod places;
mod plugin_accounts;
mod plugins;
mod post_download;
mod postprocess;
mod prepare;
mod replace;
mod resolve;
mod settings;
mod speed;
mod subtitles;
mod toolbox;
mod transcode;
mod video;
mod web_task;
/// 符号链接只在类 Unix 系统上建
#[cfg(all(test, unix))]
mod web_tests;

pub use batches::SubmitOutcome;
pub use cloud::{CloudPhase, CloudPluginOption, CloudProgress};
pub use output::{OutputEntries, OutputPreview};
pub use plugins::{GitHub, PluginConfig};
pub use prepare::{
    Answer, BrowserVideo, DuplicateChoice, DuplicateOffer, Offer, PasteProbeHandle,
    PasteVideoPreview, PasteVideoProbe, Recognized, RequiredTracksCheck, Stage, Step, StreamOption,
    StreamSource, default_web_subtitles, resolve_required_hls_tracks, resolve_required_web_tracks,
};
pub use replace::{MismatchItem, ReplaceInput, ReplaceOutcome, UnconfirmedSource};
pub use resolve::Resolved;
pub use settings::Setting;
pub use subtitles::{
    AppendSubtitles, AppendSubtitlesOutcome, AppendableSubtitleTrack, can_append_subtitles,
    subtitle_format_label,
};
pub use video::{EpisodeResolveTarget, has_untried_video_episode_candidate};
pub use web_task::WebProgress;

use crate::intake::{self, Intake, Rejected};
use crate::preference::StoredPreference;
use crate::public_trackers::{self, PublicTrackers};
use crate::store::{self, Store};
use crate::task::{Draft, DraftKind};
use crate::torrent::{self, Bt, Outcome, Resume, SeedEnd, Seeder};
use crate::update::{self, Release, Restart, UpdateFeed, Version};
use crate::{
    CloudSpec, Error, Failure, FailureKind, FileSpec, Finished, HlsSpec, Kind, MetadataProgress,
    OutputKind, OutputSpec, SavedTorrent, Seeding, Settings, Status, Task, TaskId, TaskSpec,
    TorrentInfo, TorrentNetwork, TorrentProgress, TorrentSpec, WebSpec, naming,
};
use solen_cloud::pikpak;

/// MCP 创建下载任务的幂等结果。
#[derive(Debug, Clone)]
pub struct McpCreateOutcome {
    pub task: Task,
    /// `true` 表示命中幂等键或同归一化 URL 在途任务，直接复用原任务而未重复新建。
    pub deduplicated: bool,
    /// 命中去重时的原因（`"idempotency_key"` 或 `"in_flight_url"`）。
    pub deduplication_reason: Option<&'static str>,
}

/// 归一化下载 URL（供 MCP 幂等建单与同链接在途查重使用）：
/// - 小写协议与主机名、去掉默认端口（HTTP 80 / HTTPS 443）、去掉 `#fragment`；
/// - `magnet:` 链接提取标准化的 info_hash（统一小写，去重排序追踪器无关参数）。
pub fn normalize_mcp_url(url: &Url) -> String {
    if url.scheme().eq_ignore_ascii_case("magnet")
        && let Some(hash) = crate::batch::magnet_info_hash(url)
    {
        return format!("magnet:?xt=urn:btih:{}", hash.to_ascii_lowercase());
    }
    let mut cloned = url.clone();
    cloned.set_fragment(None);
    let scheme = cloned.scheme().to_ascii_lowercase();
    if (scheme == "http" && cloned.port() == Some(80))
        || (scheme == "https" && cloned.port() == Some(443))
    {
        let _ = cloned.set_port(None);
    }
    cloned.as_str().to_owned()
}

fn json_value_marked_adult(val: &serde_json::Value) -> bool {
    match val {
        serde_json::Value::Bool(true) => true,
        serde_json::Value::Number(n) => n.as_i64() == Some(1),
        serde_json::Value::String(s) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "adult" | "nsfw" | "18+" | "r18"
        ),
        serde_json::Value::Object(obj) => obj.iter().any(|(k, v)| {
            let kl = k.to_ascii_lowercase();
            if matches!(
                kl.as_str(),
                "adult" | "is_adult" | "adult_only" | "nsfw" | "r18" | "content_rating"
            ) || kl.contains("adult")
            {
                json_value_marked_adult(v)
            } else {
                false
            }
        }),
        serde_json::Value::Array(arr) => arr.iter().any(json_value_marked_adult),
        _ => false,
    }
}

fn sha256_hex_str(input: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn unwrap_mcp_embedded_ipv4(v6: std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return Some(v4);
    }
    let segs = v6.segments();
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0] {
        return Some(std::net::Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            segs[6] as u8,
            (segs[7] >> 8) as u8,
            segs[7] as u8,
        ));
    }
    if segs[0] == 0x2002 {
        return Some(std::net::Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            segs[1] as u8,
            (segs[2] >> 8) as u8,
            segs[2] as u8,
        ));
    }
    if segs[0] == 0x2001 && segs[1] == 0x0000 {
        return Some(std::net::Ipv4Addr::new(
            ((segs[6] >> 8) as u8) ^ 0xff,
            (segs[6] as u8) ^ 0xff,
            ((segs[7] >> 8) as u8) ^ 0xff,
            (segs[7] as u8) ^ 0xff,
        ));
    }
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && !v6.is_unspecified() && !v6.is_loopback() {
        return Some(std::net::Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            segs[6] as u8,
            (segs[7] >> 8) as u8,
            segs[7] as u8,
        ));
    }
    None
}

/// 校验 MCP 创建下载的 HTTP/HTTPS 目标地址：
/// - 始终阻断云元数据、本机回环、链路本地、未指定与重绑定域名；
/// - 默认阻断私有局域网（RFC1918 / CGNAT / ULA / `.local` / `.internal`），仅当用户在设置显式开启 `mcp_allow_lan` 时放行局域网下载。
async fn validate_mcp_download_url(url: &Url, allow_lan: bool) -> Result<(), Error> {
    let Some(raw_host) = url.host_str() else {
        return Err(Error::InvalidInput("下载链接缺少主机名".to_owned()));
    };
    let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".nip.io")
        || host.ends_with(".sslip.io")
        || host.ends_with(".xip.io")
        || host.ends_with(".lvh.me")
        || host == "localtest.me"
        || host.ends_with(".localtest.me")
        || matches!(
            host.as_str(),
            "metadata.google.internal" | "metadata.goog" | "metadata" | "instance-data"
        )
        || host.ends_with(".metadata.goog")
    {
        return Err(Error::InvalidInput(format!(
            "MCP 不允许创建指向本机、重绑定域或云元数据主机的下载：{host}"
        )));
    }
    let is_lan_hostname = host.ends_with(".internal")
        || host.ends_with(".local")
        || host.ends_with(".lan")
        || host.ends_with(".home.arpa")
        || host.ends_with(".localdomain");
    if is_lan_hostname && !allow_lan {
        return Err(Error::InvalidInput(format!(
            "MCP 默认禁止访问内网主机 {host}（如需下载局域网 NAS 资源，请在设置 → 外部控制中开启「允许下载局域网地址」）"
        )));
    }
    let check_ip = |ip: std::net::IpAddr, is_literal: bool| -> Result<(), Error> {
        let canonical = match ip {
            std::net::IpAddr::V6(v6) => unwrap_mcp_embedded_ipv4(v6)
                .map(std::net::IpAddr::V4)
                .unwrap_or(std::net::IpAddr::V6(v6)),
            v4 => v4,
        };
        let always_blocked = match canonical {
            std::net::IpAddr::V4(v4) => {
                let oct = v4.octets();
                v4.is_loopback()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_multicast()
                    || v4.is_broadcast()
                    || oct == [100, 100, 100, 200]
                    || (is_literal && oct[0] == 198 && (oct[1] == 18 || oct[1] == 19))
            }
            std::net::IpAddr::V6(v6) => {
                let seg0 = v6.segments()[0];
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (seg0 & 0xffc0) == 0xfe80
            }
        };
        if always_blocked {
            return Err(Error::InvalidInput(format!(
                "MCP 不允许创建指向本机回环、链路本地或云元数据地址的下载：{canonical}"
            )));
        }
        if !allow_lan {
            let private_or_lan = match canonical {
                std::net::IpAddr::V4(v4) => {
                    let [a, b, ..] = v4.octets();
                    v4.is_private() || (a == 100 && (64..=127).contains(&b))
                }
                std::net::IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
            };
            if private_or_lan {
                return Err(Error::InvalidInput(format!(
                    "MCP 默认禁止创建指向私有局域网地址的下载：{canonical}（可在设置 → 外部控制中开启「允许下载局域网地址」）"
                )));
            }
        }
        Ok(())
    };
    let unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = unbracketed.parse::<std::net::IpAddr>() {
        return check_ip(ip, true);
    }
    let is_rfc2606_reserved = matches!(
        host.as_str(),
        "test" | "example" | "invalid" | "example.com" | "example.org" | "example.net"
    ) || host.ends_with(".test")
        || host.ends_with(".example")
        || host.ends_with(".invalid")
        || host.ends_with(".example.com")
        || host.ends_with(".example.org")
        || host.ends_with(".example.net");
    if !is_rfc2606_reserved {
        if !host.contains('.') && !allow_lan {
            return Err(Error::InvalidInput(format!(
                "MCP 默认禁止访问无后缀内网主机名：{host}"
            )));
        }
        let port = url.port_or_known_default().unwrap_or(80);
        let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|err| {
                Error::InvalidInput(format!("无法解析下载主机 {host}，已拒绝创建任务：{err}"))
            })?
            .collect();
        if addrs.is_empty() {
            return Err(Error::InvalidInput(format!(
                "下载主机 {host} 未解析到任何有效地址，已拒绝创建任务"
            )));
        }
        for addr in addrs {
            check_ip(addr.ip(), false)?;
        }
    }
    Ok(())
}

async fn run_followed_works_poller(weak: std::sync::Weak<Shared>) {
    let mut interval = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(60 * 60),
        Duration::from_secs(60 * 60),
    );
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let Some(shared) = weak.upgrade() else {
            break;
        };
        if shared.closed.load(Ordering::Relaxed) {
            break;
        }
        let folder = shared.settings().ok().and_then(|s| s.folder);
        let _ = shared.check_followed_works_updates(folder).await;
    }
}

/// 判断 URL 是否命中任何已启用的成人认领插件或已保存的成人多源实例主机（供 MCP 创建下载强制排除）。
fn is_url_claimed_by_adult_plugin(shared: &Shared, url: &Url) -> bool {
    if let Ok(solen_plugin::ClaimDecision::Plugin(plugin_id)) =
        shared.plugins.claims().lookup_sync(url)
        && let Some(runner) = shared.plugins.runner(&plugin_id)
    {
        for (key, val) in runner.user_settings() {
            let kl = key.to_ascii_lowercase();
            let is_adult_key = matches!(
                kl.as_str(),
                "adult" | "is_adult" | "adult_only" | "nsfw" | "r18" | "content_rating" | "rating"
            ) || kl.contains("adult");
            if (is_adult_key && json_value_marked_adult(val))
                || (matches!(
                    val,
                    serde_json::Value::Object(_) | serde_json::Value::Array(_)
                ) && json_value_marked_adult(val))
            {
                return true;
            }
        }
    }
    if let Some(target_host) = url
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
    {
        let adult_hosts: HashSet<String> = {
            let mut store = lock(&shared.store);
            if let Ok(tx) = store.transaction()
                && let Ok(instances) = crate::video_store::list_instances(&tx, None)
            {
                instances
                    .into_iter()
                    .filter(|inst| {
                        inst.is_adult
                            || json_value_marked_adult(&serde_json::Value::Object(
                                inst.fields
                                    .iter()
                                    .map(|(k, v)| (k.clone(), v.clone()))
                                    .collect(),
                            ))
                    })
                    .flat_map(|inst| {
                        inst.fields
                            .values()
                            .filter_map(|v| v.as_str())
                            .filter_map(|s| Url::parse(s.trim()).ok())
                            .filter_map(|u| {
                                u.host_str()
                                    .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect()
            } else {
                HashSet::new()
            }
        };
        if adult_hosts.contains(&target_host) {
            return true;
        }
    }
    false
}

fn resolve_mcp_folder_via_existing_ancestor(target: &Path) -> Result<PathBuf, Error> {
    // 先将路径重组为无尾斜杠的标准 PathBuf，防止 POSIX 尾斜杠触发悬空符号链接返回 NotFound
    let mut existing: PathBuf = target.components().collect();
    let mut suffix = Vec::new();
    loop {
        match std::fs::symlink_metadata(&existing) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(Error::InvalidInput(
                        "MCP 保存目录路径中禁止包含符号链接".to_owned(),
                    ));
                }
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = existing.file_name() else {
                    break;
                };
                suffix.push(name.to_os_string());
                let Some(parent) = existing.parent() else {
                    break;
                };
                existing = parent.to_path_buf();
            }
            Err(cause) => {
                return Err(Error::Io {
                    action: crate::IoAction::Normalize,
                    path: existing,
                    cause,
                });
            }
        }
    }
    let mut resolved = std::fs::canonicalize(&existing)
        .or_else(|_| std::path::absolute(&existing))
        .map_err(|cause| Error::Io {
            action: crate::IoAction::Normalize,
            path: existing,
            cause,
        })?;
    for seg in suffix.into_iter().rev() {
        resolved.push(seg);
    }
    Ok(resolved)
}

/// 校验 MCP 指定的保存目录严格落在用户默认下载目录 `base_folder` 之内（防止经 MCP 写任意系统或插件目录，含悬空符号链接逃逸）。
fn validate_mcp_target_folder(base_folder: &Path, requested: &Path) -> Result<PathBuf, Error> {
    if !requested.is_absolute() {
        return Err(Error::RelativeFolder(requested.to_path_buf()));
    }
    if requested.components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )
    }) {
        return Err(Error::InvalidInput(
            "MCP 保存目录不允许包含 '..' 或 '.' 路径段".to_owned(),
        ));
    }
    let canonical_base = resolve_mcp_folder_via_existing_ancestor(base_folder)?;
    let resolved = resolve_mcp_folder_via_existing_ancestor(requested)?;
    if !resolved.starts_with(&canonical_base) {
        return Err(Error::InvalidInput(format!(
            "MCP 保存目录必须位于默认下载目录（{}）或其子目录内",
            canonical_base.display()
        )));
    }
    // 最终基于 canonical_base 逐段检查每一层相对分量，彻底消除路径别名（如 `/tmp` vs `/private/tmp`）与尾斜杠差异
    if let Ok(rel) = resolved.strip_prefix(&canonical_base) {
        let mut cursor = canonical_base.clone();
        for comp in rel.components() {
            cursor.push(comp.as_os_str());
            match std::fs::symlink_metadata(&cursor) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(Error::InvalidInput(
                        "MCP 保存目录路径中禁止包含符号链接".to_owned(),
                    ));
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                Err(cause) => {
                    return Err(Error::Io {
                        action: crate::IoAction::Normalize,
                        path: cursor,
                        cause,
                    });
                }
            }
        }
    }
    Ok(resolved)
}

/// 同一任务两次进度事件之间至少隔多久：界面每秒最多重画十次进度。
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
/// 读任务目录最多等多久：网络盘没有响应时不让调用方一直等。
const INSPECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 关闭服务时，等取消了的任务停下并写进结束状态、等运行时的阻塞线程，各最多等多久。
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// 新建时检查保存目录里的名字最多等多久：网络盘没有响应时不让新建一直挂着。
const NAMING_TIMEOUT: Duration = Duration::from_secs(10);
/// 网络检测最多做多久：解析各 3 秒、两轮各等 2 秒、经代理的握手最多 10 秒，并行做完约 10 秒。
const NETWORK_CHECK_TIMEOUT: Duration = Duration::from_secs(25);
/// 设了 BT 代理时多久看一眼它（见 `Shared::watch_torrent_proxy`）。
const PROXY_RECHECK: Duration = Duration::from_secs(30);
/// BT 代理能用时多久复查一次：经代理问各 DHT 引导节点一次。代理切到不转发 UDP 的节点时 libtorrent 不报错，只能靠复查
/// 发现。
const PROXY_RECHECK_USABLE: Duration = Duration::from_secs(10 * 60);
/// 放弃（等任务停下、删任务目录）最多等多久；删大目录也在这之内做完。
const DISCARD_TIMEOUT: Duration = Duration::from_secs(30);
/// BT 会话启动后首次持久化 DHT 路由表的等待时长与之后定期持久化间隔。
const DHT_FIRST_SAVE: Duration = Duration::from_secs(60);
const DHT_SAVE_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// 手动「检测网络」遇公共 tracker 列表尚未拉取时，本次按需拉取最多等待多久（留足时间给后续 UDP 探测）。
const NETWORK_PUBLIC_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// BT 任务持续 `0 peers` 或极低速（低于此阈值）超过 [`TORRENT_STALL_YIELD_AFTER`] 后自动让出并发槽位，
/// 转入后台低占探测态，避免冷门磁力/种子堵死排队中的 HTTP 与视频下载。
const TORRENT_STALL_RATE_BPS: u64 = 10 * 1024;
const TORRENT_STALL_YIELD_AFTER: Duration = Duration::from_secs(20);
/// 后台让槽中的 BT 任务连续多少次进度采样恢复有效传输后，尝试重新纳管并发槽位。
const TORRENT_RECOVER_TICKS: u32 = 2;

/// 新建任务时的原子附加选项（供外部 RPC 兼容层与新建入口在首次探测前一次性生效）。
#[derive(Debug, Default, Clone)]
pub struct AddOptions {
    pub suggested_filename: Option<String>,
    pub proxy: crate::TaskProxy,
    pub speed_limit: Option<std::num::NonZeroU64>,
    pub start_paused: bool,
    pub postprocess: Option<crate::TaskPostprocessBinding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TorrentSlotAction {
    None,
    Yield,
    Reclaim,
}

/// 运行中 BT 任务的停滞让槽与恢复纳管状态机。
#[derive(Debug)]
struct TorrentSlotTracker {
    yield_after: Duration,
    stalled_since: Option<Instant>,
    recover_ticks: u32,
}

impl TorrentSlotTracker {
    fn new(yield_after: Duration) -> Self {
        Self {
            yield_after,
            stalled_since: None,
            recover_ticks: 0,
        }
    }

    fn update(
        &mut self,
        progress: &TorrentProgress,
        occupies_slot: bool,
        now: Instant,
    ) -> TorrentSlotAction {
        match progress.phase {
            crate::TorrentPhase::Seeding | crate::TorrentPhase::Finishing => {
                self.stalled_since = None;
                self.recover_ticks = 0;
                if occupies_slot {
                    TorrentSlotAction::Yield
                } else {
                    TorrentSlotAction::None
                }
            }
            crate::TorrentPhase::Checking { .. } => {
                self.stalled_since = None;
                self.recover_ticks = 0;
                TorrentSlotAction::None
            }
            crate::TorrentPhase::Downloading => {
                let stalled =
                    progress.peers == 0 || progress.download_rate < TORRENT_STALL_RATE_BPS;
                if stalled {
                    self.recover_ticks = 0;
                    if occupies_slot {
                        let since = *self.stalled_since.get_or_insert(now);
                        if now.saturating_duration_since(since) >= self.yield_after {
                            self.stalled_since = None;
                            return TorrentSlotAction::Yield;
                        }
                    }
                    TorrentSlotAction::None
                } else {
                    self.stalled_since = None;
                    if !occupies_slot {
                        self.recover_ticks += 1;
                        if self.recover_ticks >= TORRENT_RECOVER_TICKS {
                            self.recover_ticks = 0;
                            return TorrentSlotAction::Reclaim;
                        }
                    }
                    TorrentSlotAction::None
                }
            }
        }
    }
}

/// 正在下载的更新（[`Handle::download_update`]）。
pub struct UpdateDownload {
    /// 已下的字节数
    pub received: watch::Receiver<u64>,
    pub done: AbortOnDropHandle<Result<Downloaded, Error>>,
}

/// 已下载并通过 `minisign` 离线验签的安装包，交给 [`Handle::install_update`] 完成安装与重启。
#[derive(Debug, Clone)]
pub struct Downloaded {
    pub version: Version,
    path: PathBuf,
    /// 下载目录（[`UpdateFeed::dir`]）
    dir: PathBuf,
}

impl Downloaded {
    /// 已验签的安装包文件是否仍存在于磁盘上（供安装失败重试时决定是否复用）。
    pub fn is_present(&self) -> bool {
        self.path.is_file()
    }
}

/// 媒体警告涉及的流类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaStreamKind {
    Video,
    Audio,
    Subtitle,
}

impl MediaStreamKind {
    pub fn label(self, lang: crate::Language) -> &'static str {
        match (self, lang) {
            (Self::Video, crate::Language::Hans) => "视频",
            (Self::Video, crate::Language::Hant) => "視訊",
            (Self::Video, crate::Language::English) => "video",
            (Self::Audio, crate::Language::Hans) => "音频",
            (Self::Audio, crate::Language::Hant) => "音訊",
            (Self::Audio, crate::Language::English) => "audio",
            (Self::Subtitle, crate::Language::Hans) => "字幕",
            (Self::Subtitle, crate::Language::Hant) => "字幕",
            (Self::Subtitle, crate::Language::English) => "subtitle",
        }
    }
}

/// 媒体流来源位置（供结构化三语告警使用，避免暴露 Rust Debug 格式）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaStreamOrigin {
    Track { group: usize, track: usize },
    Input(usize),
}

impl MediaStreamOrigin {
    pub fn label(self, lang: crate::Language) -> String {
        match (self, lang) {
            (Self::Track { group, track }, crate::Language::Hans) => {
                format!("第 {} 组第 {} 条轨", group + 1, track + 1)
            }
            (Self::Track { group, track }, crate::Language::Hant) => {
                format!("第 {} 組第 {} 條軌", group + 1, track + 1)
            }
            (Self::Track { group, track }, crate::Language::English) => {
                format!("group {} track {}", group + 1, track + 1)
            }
            (Self::Input(index), crate::Language::Hans) => format!("第 {} 个输入", index + 1),
            (Self::Input(index), crate::Language::Hant) => format!("第 {} 個輸入", index + 1),
            (Self::Input(index), crate::Language::English) => format!("input #{}", index + 1),
        }
    }
}

/// 合并未写入轨道或直播字幕中断的结构化三语告警。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaWarning {
    /// 输入流中未合入成品的额外轨道（来自 `MediaReport::unused`）
    UnusedStream {
        origin: MediaStreamOrigin,
        stream_kind: MediaStreamKind,
        index: usize,
        codec: String,
        language: Option<String>,
    },
    /// 直播录制的字幕轨尾部未录到
    LiveSubtitleGap {
        session: u32,
        track: usize,
        at: Option<Duration>,
    },
}

impl MediaWarning {
    /// 按界面语言渲染完整的媒体警告说明。
    pub fn text(&self, lang: crate::Language) -> String {
        match self {
            Self::UnusedStream {
                origin,
                stream_kind,
                index,
                codec,
                language,
            } => {
                let origin = origin.label(lang);
                let kind = stream_kind.label(lang);
                let lang_suffix = language
                    .as_deref()
                    .map_or_else(String::new, |l| format!(" · {l}"));
                match lang {
                    crate::Language::Hans => {
                        format!(
                            "{origin} 中的{kind}流 {index}（{codec}{lang_suffix}）未写入合并文件"
                        )
                    }
                    crate::Language::Hant => {
                        format!(
                            "{origin} 中的{kind}串流 {index}（{codec}{lang_suffix}）未寫入合併檔案"
                        )
                    }
                    crate::Language::English => {
                        format!(
                            "Unused {kind} stream #{index} ({codec}{lang_suffix}) in {origin} was not written"
                        )
                    }
                }
            }
            Self::LiveSubtitleGap { session, track, at } => {
                let session = *session + 1;
                let track = *track + 1;
                match (at, lang) {
                    (Some(at), crate::Language::Hans) => {
                        let s = at.as_secs();
                        format!(
                            "第 {session} 段录制的轨道 {track} 在约 {:02}:{:02}:{:02} 后未录到字幕",
                            s / 3600,
                            s / 60 % 60,
                            s % 60
                        )
                    }
                    (Some(at), crate::Language::Hant) => {
                        let s = at.as_secs();
                        format!(
                            "第 {session} 段錄製的軌道 {track} 在約 {:02}:{:02}:{:02} 後未錄到字幕",
                            s / 3600,
                            s / 60 % 60,
                            s % 60
                        )
                    }
                    (Some(at), crate::Language::English) => {
                        let s = at.as_secs();
                        format!(
                            "Session {session} track {track} stopped recording subtitles after ~{:02}:{:02}:{:02}",
                            s / 3600,
                            s / 60 % 60,
                            s % 60
                        )
                    }
                    (None, crate::Language::Hans) => {
                        format!("第 {session} 段录制的轨道 {track} 未写入字幕")
                    }
                    (None, crate::Language::Hant) => {
                        format!("第 {session} 段錄製的軌道 {track} 未寫入字幕")
                    }
                    (None, crate::Language::English) => {
                        format!("Session {session} track {track} wrote no subtitles")
                    }
                }
            }
        }
    }
}

/// 服务发给各订阅方（[`Handle::subscribe`]）的事件。同一任务的事件按发生的先后到。
#[derive(Debug, Clone)]
pub enum Event {
    /// 建了任务（不论由谁建的）；同一任务的其他事件都在它之后。之后存储写不进而没建成时随即发 [`Event::Removed`]
    Added { task: Box<Task> },
    /// 任务在存储里的内容变了（状态、标题、种类与输出、请求头、是否做种、完成的时刻与运行时长）：`task` 为变了之后的。
    /// 任务停下时先发它，再发带着附带信息的 [`Event::Ended`]
    Changed { task: Box<Task> },
    /// 还没定下的任务准备到了哪一步，或停下等用户时的可选项（同 [`Handle::stage`]）。任务不再准备（定下、暂停、
    /// 失败、放弃）时不另发，见那时的 [`Event::Changed`] 或 [`Event::Removed`]。None：任务照旧在等用户，而可选项
    /// 不在了（它停在网页上，宿主关掉了网页），要 [`Handle::resume`] 重新准备。
    ///
    /// 定下的任务到网页里登录（[`Handle::open_page`]）的期间也发：排着网页的名额、网页开着等用户登录、登录好了；这
    /// 一轮结束（登录好了随即继续、不登录了、网页没了、被取消）时发 None
    Stage {
        id: TaskId,
        stage: Option<Box<Stage>>,
    },
    /// 任务的记录删了（放弃做完、从列表移除，或刚建的任务没能记进存储）
    Removed { id: TaskId },
    /// 开始放弃任务（不论由谁放弃）：做完（[`Event::Discarded`]）之前不能对它做别的
    Discarding { id: TaskId },
    /// 放弃做完了：`result` 为留下的东西，这之前已发 [`Event::Removed`]；或没做成的原因，任务还在
    Discarded {
        id: TaskId,
        result: Result<Vec<Leftover>, String>,
    },
    /// 运行中的 HLS 任务的进度快照；同一任务两次之间至少隔 100 毫秒，进度没变时不发
    Progress { id: TaskId, progress: Box<Progress> },
    /// 运行中的 HTTP-FLV 直播任务的实时进度快照（时长、字节、分段数与断流重连状态）
    FlvLiveProgress {
        id: TaskId,
        progress: Box<crate::FlvLiveProgress>,
    },
    /// 运行中的文件任务的进度快照，节流同上
    FileProgress {
        id: TaskId,
        progress: Box<FileProgress>,
    },
    /// 运行中或在做种的 BT 任务的进度快照，约每半秒一次
    TorrentProgress {
        id: TaskId,
        progress: Box<TorrentProgress>,
    },
    /// 运行中的云离线任务的进度：网盘在下时约每 5 秒一次，下文件时节流同上
    CloudProgress {
        id: TaskId,
        progress: Box<CloudProgress>,
    },
    /// 运行中的网页视频任务的进度：解析、等待、各路的下载（节流同上）与合并
    WebProgress {
        id: TaskId,
        progress: Box<WebProgress>,
    },
    /// 已完成的 BT 任务开始做种（下完接着做、[`Handle::seed`]，或打开应用时接着上次的）
    SeedingStarted { id: TaskId },
    /// 做种时定时存进度没存成（`reason` 为原因）：照常做种，下一次再存；这期间的上传与做种时长要等存成了才记下
    SeedingNotSaved { id: TaskId, reason: String },
    /// 做种停了：`end` 为原因。`unsaved` 为 Some 时停下时的进度与「不再做种」没能写进存储，下次打开时照存储里的（可能
    /// 接着做种）
    SeedingEnded {
        id: TaskId,
        end: SeedEnd,
        unsaved: Option<String>,
    },
    /// 任务停下；还没定下的任务的一轮准备停下（暂停、失败、停下等用户）时也发。停在网页上等用户（[`crate::Ask::Page`]）
    /// 时这一轮没停下，不发；它因网页没了而停下时发，状态照旧。`result` 在状态为 [`Status::Done`] 时为写出的结果，`total` 同 [`Task::total`]，`leftovers` 为完成时
    /// 没删掉的东西（被替换的旧输出、没删干净的任务目录等，输出不受影响）。`unsaved` 为 Some 时状态没能写进存储：服务
    /// 记着它，下一次写存储（任何操作或 [`Handle::flush`]）时补写，[`Handle::tasks`] 也按它返回；补写之前服务关闭
    /// 而补写不进的，下次打开时按暂停处理
    Ended {
        id: TaskId,
        status: Status,
        result: Option<Finished>,
        total: Option<usize>,
        /// 本次录制结束后的全部记录。存储忙而无法发出 Changed 时也随结束状态交付。
        recording: Option<crate::RecordingLog>,
        leftovers: Vec<Leftover>,
        unsaved: Option<String>,
    },
    /// 合并时未写入的音视频流或直播中断的字幕，输出仍可用（三语结构化）。
    MediaWarning { id: TaskId, warning: MediaWarning },
    /// 运行中记点播的总片数时存储写不进（`error` 为原因）；任务照常运行，停下时随结束状态再写一次
    TotalUnsaved { id: TaskId, error: String },
    /// 新建任务时存储写不进，已开始的任务取消了，但磁盘上留下了东西：没删干净的任务目录，或取消前已写出的输出。它们
    /// 不在任何任务名下，要用户处理
    Orphaned { paths: Vec<PathBuf>, reason: String },
    /// 设置改了（不论由谁改的）：新的见 [`Handle::settings`]
    SettingsChanged,
    /// 插件 `id` 的状态、设置或记录变了（新的见 [`Handle::plugins`]）
    Plugin { id: String },
    /// 已配置的插件仓库列表发生了增删（新的见 [`Handle::plugin_repos`]）
    PluginReposChanged,
    /// 单输出文件完成后校验的实时进度（`done` / `total` 字节），计算完毕后会发 [`Event::Changed`] 携带哈希值
    ChecksumProgress { id: TaskId, done: u64, total: u64 },
    /// 单输出文件完成后校验读取文件、读设置或写库失败，明确向调用方报告原因（写库失败时结果另入待补写）
    ChecksumFailed { id: TaskId, reason: String },
    /// 全局限速分配器读取设置失败时发出（保留上一次有效限速，不解除限速，每秒继续重试）
    SpeedLimitUnavailable { reason: String },
    /// 浏览器扩展的注册状态或最近一次连接状态发生变化（新的见 [`Handle::browser_statuses`]）
    BrowserChanged,
    /// 本地离线无损工具箱作业进度或终态更新
    ToolboxChanged(Box<crate::ToolboxJob>),
    /// 浏览器扩展交接的下载未能建任务：列表底部提示原因，浏览器保留其自身下载
    BrowserHandoffFailed {
        browser: crate::BrowserKind,
        reason: String,
    },
    /// 扩展按站点授权读取普通窗口 Cookie 的任务级进度与结果通知
    ExtensionCookieState {
        id: TaskId,
        state: crate::ExtensionCookieState,
    },
    /// 扩展按站点授权读取普通窗口 Cookie 的插件级进度与结果通知
    PluginExtensionCookieState {
        plugin_id: String,
        state: crate::ExtensionCookieState,
    },
    /// 新建了批量预览批次；若由单任务解析返回 `Entries` 原子转化而来，则附带被替换的原占位 `TaskId`
    BatchAdded {
        batch: Box<crate::Batch>,
        replaced_task: Option<TaskId>,
    },
    /// 批次的探测结果、勾选、偏好或阶段变了
    BatchChanged { batch: Box<crate::Batch> },
    /// 批次已被放弃或所有关联子任务已全部移除
    BatchRemoved { id: crate::BatchId },
    /// 过期恢复任务已通过身份核对并切换为新来源
    SourceReplaced { id: TaskId },
    /// 过期恢复任务换源核对未通过（`Some`）或未确认状态已清除（`None`）
    SourceUnconfirmed {
        id: TaskId,
        unconfirmed: Option<UnconfirmedSource>,
    },
    /// 上游缺少强校验器且任务无预设哈希，本次续传/换源经多点抽样核对通过，建议完成后核对文件哈希
    WeakResumeVerified { id: TaskId },
    /// 分时段调度生效规则、有效并发/限速或「直播占满总限速导致普通任务降速」提示状态发生变化
    ScheduleChanged,
    /// 「全部必选任务完成后睡眠/关机」状态、倒计时剩余秒数或被拦截原因发生变化
    AfterQueueChanged { state: crate::AfterQueueState },
    /// 全部完成后睡眠/关机的可取消倒计时归零且复核安全门禁通过，由宿主界面执行系统安全原语
    AfterQueueTriggered { action: crate::AfterQueueAction },
    /// 后台有损转码队列作业状态或进度发生变化
    TranscodeChanged(Box<crate::TranscodeJob>),
    /// 后台有损转码配置或组件状态发生变化
    TranscodeConfigChanged(Box<crate::TranscodeConfig>),
    /// 直播预约状态发生变化
    LiveReservationChanged(Box<crate::LiveReservation>),
    /// 直播预约开播探测在途状态发生变化（`probing` 为 `true` 表示正在探活，`false` 表示本轮探活已结束）
    LiveReservationProbing {
        id: crate::LiveReservationId,
        probing: bool,
    },
    /// 直播预约记录已从任务库中删除
    LiveReservationRemoved { id: crate::LiveReservationId },
    /// 后台多步媒体后处理流水线作业状态或进度发生变化
    PostprocessChanged(Box<crate::PipelineJob>),
    /// 流水线预设列表或自动触发规则发生变化
    PostprocessPresetsChanged,
    /// 同构多源实例、影视追更、拆开记忆、搜索历史或隔离收藏发生变化
    VideoStateChanged,
}

/// 一个任务此刻的样子（[`Handle::snapshot`]）。
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub task: Task,
    /// 同 [`Handle::stage`]
    pub stage: Option<Stage>,
    /// 同 [`Handle::actions`]
    pub plan: crate::Plan,
    /// 最近一次换源身份核对未通过的详情（仅存内存）
    pub unconfirmed_source: Option<UnconfirmedSource>,
    /// 可用于「交给〈插件名〉重新解析」的已装启用插件：`(插件编号, 显示名, 多语言显示名)`
    pub replaceable_plugin: Option<(String, String, solen_plugin::Translations)>,
}

/// 事件的接收端，在任何执行器上都可等待。
pub type Events = mpsc::UnboundedReceiver<Event>;

/// 事件的发送端：每个订阅方各有一条无界队列、各收到一份，先后一致；接收端已丢弃的订阅方随下一次发送去掉。
#[derive(Clone, Default)]
pub(crate) struct Outbox {
    subscribers: Arc<Mutex<Vec<mpsc::UnboundedSender<Event>>>>,
    app_log: Arc<Mutex<crate::diagnostics::AppLog>>,
    saw_done: Arc<AtomicBool>,
    saw_failed_or_waiting: Arc<AtomicBool>,
    checksum_failures: Arc<std::sync::atomic::AtomicUsize>,
    schedule_wake: Arc<Notify>,
}

impl Outbox {
    fn schedule_wake(&self) -> Arc<Notify> {
        self.schedule_wake.clone()
    }

    fn take_after_queue_signals(&self) -> (bool, bool, usize) {
        (
            self.saw_done.swap(false, Ordering::AcqRel),
            self.saw_failed_or_waiting.swap(false, Ordering::AcqRel),
            self.checksum_failures.swap(0, Ordering::AcqRel),
        )
    }

    fn reset_after_queue_signals(&self) {
        self.saw_done.store(false, Ordering::Release);
        self.saw_failed_or_waiting.store(false, Ordering::Release);
        self.checksum_failures.store(0, Ordering::Release);
    }

    fn subscribe(&self) -> Events {
        let (sender, receiver) = mpsc::unbounded_channel();
        lock(&self.subscribers).push(sender);
        receiver
    }

    fn record_log(&self, category: &str, message: &str) {
        let line = crate::diagnostics::AppLog::format_entry(category, message);
        lock(&self.app_log).push_formatted(line);
    }

    fn snapshot_logs(&self) -> Vec<String> {
        lock(&self.app_log).snapshot()
    }

    fn report_unused(&self, id: TaskId, report: &hs_m3u8_core::remux::MediaReport) {
        for stream in &report.unused {
            let stream_kind = match stream.shape {
                Shape::Video { .. } => MediaStreamKind::Video,
                Shape::Audio { .. } => MediaStreamKind::Audio,
                Shape::Subtitle { .. } => MediaStreamKind::Subtitle,
            };
            let origin = match stream.at {
                hs_m3u8_core::remux::Origin::Track { group, track } => {
                    MediaStreamOrigin::Track { group, track }
                }
                hs_m3u8_core::remux::Origin::Input(index) => MediaStreamOrigin::Input(index),
            };
            self.send(Event::MediaWarning {
                id,
                warning: MediaWarning::UnusedStream {
                    origin,
                    stream_kind,
                    index: stream.index,
                    codec: stream.shape.codec().to_owned(),
                    language: stream.language.clone(),
                },
            });
        }
    }

    fn report_output(&self, id: TaskId, output: &Output) {
        if let Some(file) = &output.merged {
            self.report_unused(id, &file.report);
        }
        if let Some(live) = &output.live {
            for tail in &live.unrecorded_tails {
                self.send(Event::MediaWarning {
                    id,
                    warning: MediaWarning::LiveSubtitleGap {
                        session: tail.session,
                        track: tail.track,
                        at: tail.at,
                    },
                });
            }
        }
    }

    fn send(&self, event: Event) {
        let mut wake = false;
        match &event {
            Event::Ended { status, .. } => match status {
                Status::Done => {
                    self.saw_done.store(true, Ordering::Release);
                    wake = true;
                }
                Status::Failed(_) | Status::Waiting(_) | Status::DiscardUnfinished => {
                    self.saw_failed_or_waiting.store(true, Ordering::Release);
                    wake = true;
                }
                _ => {}
            },
            Event::ChecksumFailed { .. } => {
                self.saw_failed_or_waiting.store(true, Ordering::Release);
                self.checksum_failures.fetch_add(1, Ordering::AcqRel);
                wake = true;
            }
            Event::TranscodeChanged(job) => match job.status {
                crate::TranscodeJobStatus::Done | crate::TranscodeJobStatus::Cancelled => {
                    wake = true;
                }
                crate::TranscodeJobStatus::Failed => {
                    self.saw_failed_or_waiting.store(true, Ordering::Release);
                    self.checksum_failures.fetch_add(1, Ordering::AcqRel);
                    wake = true;
                }
                crate::TranscodeJobStatus::Queued | crate::TranscodeJobStatus::Running => {}
            },
            Event::LiveReservationChanged(res) => match res.status {
                crate::LiveReservationStatus::Done | crate::LiveReservationStatus::Cancelled => {
                    wake = true;
                }
                crate::LiveReservationStatus::Failed => {
                    self.saw_failed_or_waiting.store(true, Ordering::Release);
                    self.checksum_failures.fetch_add(1, Ordering::AcqRel);
                    wake = true;
                }
                crate::LiveReservationStatus::Waiting
                | crate::LiveReservationStatus::Polling
                | crate::LiveReservationStatus::Recording => {}
            },
            Event::PostprocessChanged(job) => match job.status {
                crate::PipelineJobStatus::Done | crate::PipelineJobStatus::Cancelled => {
                    wake = true;
                }
                crate::PipelineJobStatus::Failed => {
                    self.saw_failed_or_waiting.store(true, Ordering::Release);
                    self.checksum_failures.fetch_add(1, Ordering::AcqRel);
                    wake = true;
                }
                crate::PipelineJobStatus::Queued | crate::PipelineJobStatus::Running => {}
            },
            _ => {}
        }
        record_event_log(&self.app_log, &event);
        lock(&self.subscribers).retain(|subscriber| subscriber.send(event.clone()).is_ok());
        if wake {
            self.schedule_wake.notify_one();
        }
    }
}

/// 诊断日志（`logs/app.log`）统一保持英文，避免将内部中文错误串混入英文机器日志。
fn contains_cjk(text: &str) -> bool {
    text.chars()
        .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c))
}

fn english_log_reason<'a>(reason: &'a str, fallback: &'static str) -> &'a str {
    let trimmed = reason.trim();
    if trimmed.is_empty() || contains_cjk(trimmed) {
        fallback
    } else {
        trimmed
    }
}

/// 将关键非敏感运行事件摘要写入进程内诊断日志（写入前先在无锁状态下全量脱敏，绝不记录请求头、账号原文或插件登录视图）。
fn record_event_log(log: &Mutex<crate::diagnostics::AppLog>, event: &Event) {
    let formatted = match event {
        Event::Ended {
            id,
            status: Status::Failed(failure),
            unsaved,
            ..
        } => {
            let unsaved_note = unsaved
                .as_deref()
                .map(|u| {
                    format!(
                        " (unsaved: {})",
                        english_log_reason(u, "state-persist-failed")
                    )
                })
                .unwrap_or_default();
            Some(crate::diagnostics::AppLog::format_entry(
                "task.failed",
                &format!(
                    "task={} kind={} message={}{unsaved_note}",
                    id.0,
                    failure.kind.code(),
                    failure.text(crate::Language::English)
                ),
            ))
        }
        Event::Ended {
            id,
            status: Status::Done,
            ..
        } => Some(crate::diagnostics::AppLog::format_entry(
            "task.done",
            &format!("task={}", id.0),
        )),
        Event::MediaWarning { id, warning } => Some(crate::diagnostics::AppLog::format_entry(
            "media.warn",
            &format!("task={} {}", id.0, warning.text(crate::Language::English)),
        )),
        Event::Orphaned { paths, reason } => Some(crate::diagnostics::AppLog::format_entry(
            "fs.orphan",
            &format!(
                "count={} reason={}",
                paths.len(),
                english_log_reason(reason, "cleanup-failed")
            ),
        )),
        Event::SeedingEnded {
            id,
            end: SeedEnd::Failed(reason),
            ..
        } => Some(crate::diagnostics::AppLog::format_entry(
            "bt.seed",
            &format!(
                "task={} failed={}",
                id.0,
                english_log_reason(reason, "seeding-failed")
            ),
        )),
        Event::Plugin { id } => Some(crate::diagnostics::AppLog::format_entry(
            "plugin",
            &format!("changed id={id}"),
        )),
        Event::ChecksumFailed { id, reason } => Some(crate::diagnostics::AppLog::format_entry(
            "checksum",
            &format!(
                "task={} failed={}",
                id.0,
                english_log_reason(reason, "checksum-failed")
            ),
        )),
        Event::SpeedLimitUnavailable { reason } => Some(crate::diagnostics::AppLog::format_entry(
            "speed-limit",
            &format!(
                "unavailable={}",
                english_log_reason(reason, "settings-unavailable")
            ),
        )),
        Event::BrowserHandoffFailed { browser, reason } => {
            Some(crate::diagnostics::AppLog::format_entry(
                "browser",
                &format!(
                    "handoff-failed browser={} reason={}",
                    browser.code(),
                    english_log_reason(reason, "handoff-failed")
                ),
            ))
        }
        _ => None,
    };
    if let Some(line) = formatted {
        lock(log).push_formatted(line);
    }
}

/// 磁力链接取种子信息（[`Shared::fetch_metadata`]）。
struct MetadataFetch {
    progress: watch::Receiver<MetadataProgress>,
    /// 结果为种子的续传数据；释放即停止取
    resume: MetadataHandle,
}

/// 取种子信息的句柄：可等待，结果同 [`tokio::task::JoinHandle`]。释放即停止取，加进 BT 会话的种子当场移除。
struct MetadataHandle {
    task: AbortOnDropHandle<Result<Vec<u8>, Error>>,
    slot: torrent::FetchSlot,
}

impl Future for MetadataHandle {
    type Output = Result<Result<Vec<u8>, Error>, tokio::task::JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.task).poll(cx)
    }
}

impl Drop for MetadataHandle {
    fn drop(&mut self) {
        self.slot.close();
    }
}

/// 进行中的 PikPak 登录（[`Handle::login_pikpak`]）：在系统浏览器里打开 `url`，登录后点确认。
pub struct PikPakLogin {
    /// 确认页上显示的码，供用户核对
    pub user_code: String,
    pub url: Url,
    /// 登录码到期的时刻，Unix 秒
    pub expires_at: i64,
    /// 确认了、账号记进存储即完成；释放即不再等
    pub done: AbortOnDropHandle<Result<(), Error>>,
}

/// 一个正在运行的任务：在下载、录制，或还没定下、在准备。
struct Running {
    control: Control,
    /// 停下（状态已写进存储或记为待补写、已从运行表里去掉）时变为 true
    stopped: watch::Receiver<bool>,
    /// 这次登记的编号：同一任务的登记被换掉（准备完定下后换成下载的，或准备的一轮被另一轮顶掉）之后，旧登记释放时
    /// 不动新的
    serial: u64,
    /// 在准备时：这一刻的步骤；在下载或录制时、准备的一轮停在网页上等用户时为 None
    step: Option<prepare::Step>,
    /// 开网页的一轮（找流、登录）在内置网页名额里的位子（排着或占着）；别的为 None。随登记撤掉而让出；登记被换掉时挪到
    /// [`Shared::retired`]
    seat: Option<pages::Seat>,
    /// 是否计入「同时下载数」并发上限：实际下载中的非直播任务（且非「立即开始」绕过）为 true；准备、直播与立即开始为 false
    occupies_slot: bool,
    /// 是关闭服务（[`Service::close`]）取消的它：那之前还没被取消（用户没先暂停、放弃它）
    closing: bool,
}

/// 运行中任务的控制：各种任务的进度不同。
#[derive(Clone)]
enum Control {
    Hls(JobControl),
    /// 续录或重试前先经插件重新解析来源页获取最新直播流，再启动核心录制引擎
    HlsLive {
        cancel: CancellationToken,
        stop: CancellationToken,
        active: Arc<Mutex<Option<JobControl>>>,
    },
    /// HTTP-FLV 实时直播流录制控制（支持取消暂停保全分段与手动停止写出）
    FlvLive {
        cancel: CancellationToken,
        stop: CancellationToken,
    },
    File {
        cancel: CancellationToken,
        speed_limit: watch::Sender<Option<NonZeroU64>>,
    },
    /// 取消即暂停；附带单任务限速通道与动态改选文件后的续传持久化唤醒
    Torrent {
        cancel: CancellationToken,
        speed_limit: watch::Sender<Option<NonZeroU64>>,
        save_resume: Arc<tokio::sync::Notify>,
    },
    /// 取消即暂停；附带单任务限速通道
    Cloud {
        cancel: CancellationToken,
        speed_limit: watch::Sender<Option<NonZeroU64>>,
    },
    /// 取消即暂停；附带单任务限速通道
    Web {
        cancel: CancellationToken,
        speed_limit: watch::Sender<Option<NonZeroU64>>,
    },
    /// 还没定下的任务的一轮准备：取消即暂停。定下的任务开着登录用的网页的一轮（见 `login`）也是它：取消即关掉
    /// 网页，任务照旧
    Prepare(CancellationToken),
    /// 换源与重新取址不占下载名额。读取已下载区间时共享本次换源的任务限速。
    Replace {
        cancel: CancellationToken,
        limit: Arc<solen_relay::SpeedLimit>,
    },
}

impl Control {
    fn cancel(&self) {
        match self {
            Control::Hls(control) => control.cancel(),
            Control::HlsLive { cancel, active, .. } => {
                cancel.cancel();
                if let Some(control) = lock(active).as_ref() {
                    control.cancel();
                }
            }
            Control::FlvLive { cancel, .. } => {
                cancel.cancel();
            }
            Control::File { cancel, .. }
            | Control::Torrent { cancel, .. }
            | Control::Cloud { cancel, .. }
            | Control::Web { cancel, .. }
            | Control::Replace { cancel, .. }
            | Control::Prepare(cancel) => {
                cancel.cancel();
            }
        }
    }

    /// 停止录制；文件、BT、云离线、网页视频任务与准备中的任务没有录制，什么也不做。
    fn stop(&self) {
        match self {
            Control::Hls(control) => control.stop(),
            Control::HlsLive { stop, active, .. } => {
                stop.cancel();
                if let Some(control) = lock(active).as_ref() {
                    control.stop();
                }
            }
            Control::FlvLive { stop, .. } => {
                stop.cancel();
            }
            Control::File { .. }
            | Control::Torrent { .. }
            | Control::Cloud { .. }
            | Control::Web { .. }
            | Control::Replace { .. }
            | Control::Prepare(_) => {}
        }
    }

    /// 运行中实时调整单任务下载限速；准备中的任务与直播录制忽略。
    fn set_speed_limit(&self, limit: Option<NonZeroU64>) {
        match self {
            Control::Hls(control) => control.set_speed_limit(limit),
            Control::HlsLive { .. } | Control::FlvLive { .. } | Control::Prepare(_) => {}
            Control::File { speed_limit, .. }
            | Control::Torrent { speed_limit, .. }
            | Control::Cloud { speed_limit, .. }
            | Control::Web { speed_limit, .. } => {
                speed_limit.send_replace(limit);
            }
            Control::Replace { limit: rate, .. } => rate.set(limit),
        }
    }

    fn is_core_download(&self) -> bool {
        matches!(
            self,
            Control::Hls(_)
                | Control::HlsLive { .. }
                | Control::File { .. }
                | Control::Cloud { .. }
        )
    }
}

/// 备好了、还没开始跑的一次运行：登记时（[`Shared::track`]）才跑，它发的事件都在任务开始的 [`Event::Changed`] 之后。
type Work<T> = std::pin::Pin<Box<dyn Future<Output = T> + Send>>;

/// 备好了的任务：各种任务的结果与进度不同。HLS 已在核心里跑，进度从登记时起转发；需重解析来源页的直播、文件（含防 HTML 伪装预检）与别的登记时才跑。
enum Launched {
    Hls(Job),
    HlsLive(LiveRun),
    FlvLive(FlvLiveRun),
    File(FileRun),
    Torrent(TorrentRun),
    Cloud(cloud::CloudRun),
    Web(web_task::WebRun),
}

/// HTTP-FLV 直播录制运行对象。
struct FlvLiveRun {
    cancel: CancellationToken,
    stop: CancellationToken,
    work: Work<crate::flv_live::FlvLiveOutcome>,
}

/// 需先刷新直播流地址再启动录制的运行对象。
struct LiveRun {
    cancel: CancellationToken,
    stop: CancellationToken,
    active: Arc<Mutex<Option<JobControl>>>,
    work: Work<LiveRunOutcome>,
}

struct LiveRunOutcome {
    ending: Ending,
    leftovers: Vec<Leftover>,
}

struct LiveRefreshInput {
    task: Task,
    source_page: Url,
    plugin_id: String,
    settings: Settings,
    cancel: CancellationToken,
    stop: CancellationToken,
    active: Arc<Mutex<Option<JobControl>>>,
}

/// 备好了的文件任务（预检通过后启动核心文件引擎）。
struct FileRun {
    cancel: CancellationToken,
    speed_limit: watch::Sender<Option<NonZeroU64>>,
    work: Work<Result<FileOutput, hs_m3u8_core::Error>>,
}

/// 备好了的 BT 任务。
struct TorrentRun {
    cancel: CancellationToken,
    speed_limit: watch::Sender<Option<NonZeroU64>>,
    save_resume: Arc<tokio::sync::Notify>,
    work: Work<torrent::Ended>,
}

impl Launched {
    fn cancel(&self) {
        match self {
            Launched::Hls(job) => job.control().cancel(),
            Launched::HlsLive(run) => {
                run.cancel.cancel();
                if let Some(control) = lock(&run.active).as_ref() {
                    control.cancel();
                }
            }
            Launched::FlvLive(run) => run.cancel.cancel(),
            Launched::File(run) => run.cancel.cancel(),
            Launched::Torrent(run) => run.cancel.cancel(),
            Launched::Cloud(run) => run.cancel.cancel(),
            Launched::Web(run) => run.cancel.cancel(),
        }
    }
}

/// 任务停下时要写进存储的。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ending {
    status: Status,
    result: Option<Finished>,
    /// 点播的总片数；None 时不改存储里的
    total: Option<usize>,
    /// BT 任务停下时要到的续传数据；None 时不改存储里的
    resume: Option<Resume>,
    /// BT 任务下完时接着做不做种；None 时不改存储里的
    seeding: Option<bool>,
    /// 这次运行了多久，累加进 [`Task::active`]；准备的一轮停下时为零
    ran: Duration,
    /// 完成的时刻，Unix 秒；没完成时为 None，不改存储里的
    finished_at: Option<i64>,
    /// 进入 `Status::Waiting(Ask::AccountRequired)` 时一并持久化的插件与等待目标
    account_wait: Option<crate::AccountWait>,
    /// 网页视频任务低频持久化的已下载暂存字节数；None 时不改存储里的
    web_saved_bytes: Option<u64>,
    /// 直播本次停下时的全部记录，包含续录前的部分。
    recording: Option<crate::RecordingLog>,
    /// HTTP-FLV 直播本次停下时的全部分段清单。
    flv_segments: Option<Vec<crate::FlvLiveSegment>>,
}

impl Ending {
    /// 以 `status` 停下，别的都不改。
    fn of(status: Status) -> Ending {
        Ending {
            status,
            result: None,
            total: None,
            resume: None,
            seeding: None,
            ran: Duration::ZERO,
            finished_at: None,
            account_wait: None,
            web_saved_bytes: None,
            recording: None,
            flv_segments: None,
        }
    }

    /// 接在还没写进存储的 `earlier` 之后停下的：两次的运行时长相加，这一次没给的总片数、续传数据沿用那一次的。
    fn after(mut self, earlier: &Ending) -> Ending {
        self.ran += earlier.ran;
        self.total = self.total.or(earlier.total);
        self.resume = self.resume.or_else(|| earlier.resume.clone());
        self.web_saved_bytes = self.web_saved_bytes.or(earlier.web_saved_bytes);
        self.recording = self.recording.or_else(|| earlier.recording.clone());
        self.flv_segments = self.flv_segments.or_else(|| earlier.flv_segments.clone());
        self
    }

    /// 把还没写进存储的结束状态叠到从存储读出的 `task` 上。
    fn overlay(&self, task: &mut Task) {
        task.status = self.status.clone();
        task.active += self.ran;
        if self.finished_at.is_some() {
            task.finished_at = self.finished_at;
        }
        task.result.clone_from(&self.result);
        if let Some(log) = &self.recording {
            task.recording.clone_from(log);
        }
        if self.total.is_some() {
            task.total = self.total;
        }
        if let Some(seeding) = self.seeding {
            task.seeding = seeding;
        }
        task.account_wait = if self.status == Status::Waiting(crate::Ask::AccountRequired) {
            self.account_wait.clone()
        } else {
            None
        };
        if let Some(bytes) = self.web_saved_bytes {
            task.web_saved_bytes = bytes;
        }
        if let Some(segments) = &self.flv_segments {
            task.flv_segments.clone_from(segments);
        }
    }
}

/// 服务的状态，运行时里的任务与界面共用。锁的顺序：先 `store`，再其余各把（其余各把之间不嵌套；`pages` 里的账
/// 自己有锁，同样排在 `store` 之后、不与别的嵌套）。
struct Shared {
    engine: Engine,
    /// 引擎 HTTP 全局最大请求数（同时约束单 HLS 任务分片并发上限，避免待调度分片过早脱离 `Fetcher::pending` 削弱快进提权响应）
    max_requests: NonZeroUsize,
    store: Mutex<Store>,
    /// 关闭了（[`Service::close`]）：不再开始任务。在 `store` 锁内置上与查看（释放服务时独占，不用锁），关闭之后开始的
    /// 任务不会漏取消
    closed: AtomicBool,
    /// 运行中的任务；登记与查询放弃中都在 `store` 锁内，继续与放弃不会交错
    running: Mutex<HashMap<TaskId, Running>>,
    /// 正在放弃的任务：放弃做完（成功或失败）之前不能继续或移除
    discarding: Mutex<HashSet<TaskId>>,
    /// 正在执行零流量补字幕的任务：与删除/移除及自身并发严格互斥
    appending_subtitles: Mutex<HashSet<TaskId>>,
    /// 正在执行通用「重新下载」流程的任务集合（覆盖全流程含 Done 非 BT 分支，防并发重复建单）
    pub(super) redownloading: Mutex<HashSet<TaskId>>,
    /// 停下了、但状态没能写进存储的任务：下一次写存储时补写
    unsaved: Mutex<HashMap<TaskId, Ending>>,
    /// 完成后算出但没能写进存储的校验值：下一次写存储时补写，读取时叠加返回
    unsaved_checksums: Mutex<HashMap<TaskId, crate::Checksums>>,
    /// 服务在运行时里起的、会改状态的任务（运行中任务的收尾、放弃、存储写不进时不要了的任务的收尾）；关闭时等它们
    tracker: TaskTracker,
    events: Outbox,
    /// 下一次运行登记的编号（见 [`Running::serial`]）
    serials: AtomicU64,
    /// 停下等用户的任务的可选项；只在内存里，重开应用后没有（磁力任务选文件的除外，见 `Shared::restore_offers`）。
    /// 增删都在 `store` 锁内，与任务状态的改动不交错
    offers: Mutex<HashMap<TaskId, prepare::Asked>>,
    /// 正在补充来源的任务保留原候选与各自的请求头，安装和登录期间不换源。
    video_choices: Mutex<HashMap<TaskId, prepare::Asked>>,
    private_pairs: Mutex<HashMap<TaskId, [store::PageTrack; 2]>>,
    private_videos: Mutex<HashMap<TaskId, Vec<BrowserVideo>>>,
    /// 内置网页的宿主与名额
    pages: pages::Pages,
    /// 被顶掉的准备的一轮（按 [`Running::serial`]）占着的网页名额：它的网页要等它停下才关，名额留到那时
    /// （`Shared::finish_flow`）才让出，宿主那边开着的网页不会多出一个
    retired: Mutex<HashMap<u64, pages::Seat>>,
    /// BT 引擎，第一次用到时建会话
    bt: Arc<Bt>,
    /// 本机 HTTP Range 边下边播服务（按需懒启动，仅绑定 127.0.0.1 + 单任务随机令牌）
    stream: crate::stream::StreamServer,
    /// 本地已完成文件离线无损工具箱作业管理器（不落盘、不占下载并发名额）
    toolbox: Arc<crate::toolbox::ToolboxManager>,
    /// 应用数据根目录（用于按需安装、验签与回退官方转码组件）
    data_dir: PathBuf,
    /// 独立后台有损转码队列运行时（不占下载与直播并发名额）
    transcode: Arc<transcode::TranscodeRuntime>,
    /// 独立后台有损转码队列调度协程；关闭时取消
    transcode_task: Mutex<Option<AbortOnDropHandle<()>>>,
    /// 独立后台多步媒体后处理流水线队列运行时（不占下载与直播并发名额）
    postprocess: Arc<postprocess::PostprocessRuntime>,
    /// 独立后台多步媒体后处理流水线调度协程；关闭时取消
    postprocess_task: Mutex<Option<AbortOnDropHandle<()>>>,
    /// 取公共 tracker 列表的任务（BT 会话建起时开始，取到为止）；关闭时取消
    public_fetch: Mutex<Option<AbortOnDropHandle<()>>>,
    /// 定期持久化 BT DHT 状态（及首次随机端口）的后台任务；关闭时取消
    dht_save: Mutex<Option<AbortOnDropHandle<()>>>,
    /// 启动后清扫旧插件文件、补装迁移插件与定期检查更新的后台任务；关闭时取消
    plugin_startup: Mutex<Option<AbortOnDropHandle<()>>>,
    /// 看着 BT 代理的任务与它看着的地址（BT 会话已建、设了代理时有，见 `Shared::watch_torrent_proxy`）；改了代理或
    /// 关闭时取消
    proxy_probe: Mutex<Option<(Url, AbortOnDropHandle<()>)>>,
    /// 代理设置改了（[`Handle::set_proxy`]）：没取到公共 tracker 列表时不等退避、立即再取
    proxy_changed: Arc<Notify>,
    /// 服务的运行时：在运行时外面（界面线程）用到 BT 引擎时，取公共 tracker 列表的任务也起在这里
    runtime: tokio::runtime::Handle,
    /// 做种的设置，随 [`Handle::set_seeding`] 改；在做种的随时照它判停不停
    seeding: watch::Sender<Seeding>,
    /// 当前设置中的界面语言镜像（随 [`Shared::configure`] 刷新），供持有 `store` 锁时无锁读取有效语言
    language: watch::Sender<Option<crate::Language>>,
    /// 在做种的（含正在加入会话、还没开始的）：停止做种经它找到，登记与查询都在 `store` 锁内
    seeders: Mutex<HashMap<TaskId, SeedControl>>,
    /// MCP 创建下载任务时的幂等查重串行门（防超时并发重试造成 TOCTOU 重复建单）
    mcp_create_gate: tokio::sync::Mutex<()>,
    /// 影视追更巡检互斥锁与后台定期巡检任务句柄
    follow_check_gate: tokio::sync::Mutex<()>,
    follow_poll_task: Mutex<Option<AbortOnDropHandle<()>>>,
    /// 插件的状态、安装与认领
    plugins: plugins::Plugins,
    /// 插件原生 `login` / `browse` 活跃交互会话表
    plugin_flows: plugin_accounts::PluginFlows,
    /// 协议 3 整文件夹 / 筛选结果游标分批下载协调器
    bulk_downloads: places::BulkDownloadRegistry,
    /// 按 `(plugin_id, instance_id)` 独立缓存的影视分类树与筛选能力元数据，附递增 epoch 防在途旧请求回写污染
    video_catalog_cache: Mutex<(u64, BTreeMap<String, crate::video::InstanceCatalogMeta>)>,
    /// 契约 HTTPS 图片受控代理加载器（无用户凭据、SSRF 防护、内存与磁盘缓存）
    image_proxy: Arc<crate::image_proxy::ImageProxy>,
    /// 跨引擎速度统计与插件限速中转
    speed: Arc<speed::SpeedManager>,
    /// 跨引擎全局限速分配协程；关闭时取消
    speed_task: Mutex<Option<AbortOnDropHandle<()>>>,
    /// 定时开始、分时段规则边界与全部完成后安全电源倒计时调度协程；关闭时取消
    schedule_task: Mutex<Option<AbortOnDropHandle<()>>>,
    /// 调度设置、任务定时或全部完成后动作变更时立即唤醒调度协程
    schedule_wake: Arc<Notify>,
    /// 是否有待触发的定时任务（启动时默认为 true 扫一次库，无记录时置 false 避免空闲轮询查库）
    has_scheduled_tasks: AtomicBool,
    /// 当前是否因直播码率占满有效总限速而导致普通非直播任务被压低速率
    live_throttling_normal: AtomicBool,
    /// 会话级「全部必选任务完成后睡眠/关机」状态（绝不持久化到 SQLite）
    after_queue: Mutex<AfterQueueRuntime>,
    /// 正在后台进行完成后校验的任务的代号与取消令牌；重入时先取消旧代，移除任务或关闭服务时取消
    checksums: Mutex<HashMap<TaskId, (u64, CancellationToken)>>,
    /// 私密/无痕窗口交接任务的敏感请求头（仅存内存，严禁写入 SQLite、日志或事件）；键存在即标记该任务为私密来源
    ephemeral_headers: Mutex<HashMap<TaskId, Vec<(String, String)>>>,
    /// 私密/无痕窗口提交的预览批次集合（仅存内存；开始下载建子任务时把无痕标记与敏感头迁入 `ephemeral_headers`）
    incognito_batches: Mutex<HashSet<crate::BatchId>>,
    /// 私密/无痕窗口预览批次条目的仅内存敏感请求头（用于后台预览探测与建子任务，严禁写入 `batch_item`）
    ephemeral_batch_headers: Mutex<HashMap<crate::BatchItemId, Vec<(String, String)>>>,
    /// 浏览器交接附带的建议文件名（仅用于准备期兜底，不入库）
    ephemeral_filenames: Mutex<HashMap<TaskId, String>>,
    /// 运行期间各浏览器扩展最近一次活跃连接记录
    browser_connections: Mutex<HashMap<crate::BrowserKind, crate::BrowserConnection>>,
    /// 已探测的本机浏览器及其 Native Messaging 注册状态缓存
    browser_registrations: Mutex<Option<Vec<(crate::BrowserKind, crate::BrowserRegistration)>>>,
    /// 通过已连接浏览器扩展按站点授权获取的普通窗口任务 Cookie（仅驻留内存，严禁写入 SQLite 或日志）
    extension_cookies: Mutex<HashMap<TaskId, ExtensionTaskCookies>>,
    /// 浏览器扩展交接单条下载时附带的结构化 Cookie 域信息（仅驻留内存，用于同站跨子域 302 重定向续带，严禁落盘）
    scoped_cookies: Mutex<HashMap<TaskId, ExtensionTaskCookies>>,
    /// 待通过 Native Messaging 投递给扩展的站点 Cookie 查询队列（仅驻留内存，最多 64 条）
    pending_cookie_queries: Mutex<BTreeMap<String, PendingCookieQuery>>,
    /// 新 Cookie 查询入队或服务关闭时的即时唤醒通知（供扩展 `cookie_push` 长轮询零延迟响应）
    cookie_query_notify: Arc<Notify>,
    /// 当前活跃的本机扩展 `cookie_push` 推送监听者集合（`poller_id -> 最近活跃时间`）
    cookie_pollers: Mutex<HashMap<String, Instant>>,
    /// 站点 Cookie 查询请求序号
    cookie_query_seq: AtomicU64,
    /// 预览态批次后台限并发探测的取消令牌与退出完成通知
    batch_probers: Mutex<HashMap<crate::BatchId, batches::BatchProberHandle>>,
    /// 正在执行退登流程中的 `(plugin_id, account_id)` 集合，用于立即阻断在途或新起的预览探测复活账号目录
    logging_out_accounts: Mutex<HashSet<(String, String)>>,
    /// 预览态批次后台探测的并发信号量
    batch_probe_permits: Arc<tokio::sync::Semaphore>,
    /// 准备阶段（HTTP `identify` 与插件 `resolve`）的并发许可信号量，防止大批量任务同时派生过多子进程
    prepare_permits: Arc<tokio::sync::Semaphore>,
    /// 由选流页（`Answer::OpenPage`）主动进入内置网页浏览找流的任务，空闲让位或暂停后继续时保持 `Entry::Page`
    browsing_pages: Mutex<HashSet<TaskId>>,
    /// 换源身份核对未通过时的待决定记录（仅存内存）
    unconfirmed_sources: Mutex<HashMap<TaskId, replace::UnconfirmedRecord>>,
    /// 换源提交时已通过复核的一次性票据（按 `(TaskId, work_dir/part_dir)` 索引，60s 内免除启动预检重复校验）
    verified_file_resumes: Mutex<HashMap<(TaskId, PathBuf), crate::file::VerifiedResumeTicket>>,
    /// 「重新下载 · 另存」新建任务时继承原任务主文件名/标题、输出容器与纯音频偏好的预设表
    redownload_presets: Mutex<HashMap<TaskId, replace::RedownloadPreset>>,
    /// 未定稿任务在准备期绑定的入口约束（仅存内存，防止暂停/失败后 `resume` 退回 `Entry::Fresh` 跨插件转发凭据或绕回插件）
    pending_entries: Mutex<HashMap<TaskId, prepare::PendingEntryMode>>,
    /// 非批次未定稿任务写入 `plugin_account` 时的真实源插件编号（仅存内存，防止站点归属切换后旧账号跨插件透传）
    pending_account_owners: Mutex<HashMap<TaskId, String>>,
}

/// 会话级「全部必选任务完成后睡眠/关机」运行态（仅驻留内存，绝不写入数据库）。
#[derive(Debug, Default)]
struct AfterQueueRuntime {
    action: crate::AfterQueueAction,
    completed_any: bool,
    had_failure_or_wait: bool,
    checksum_failures: usize,
    countdown_deadline: Option<Instant>,
    countdown_secs: Option<u32>,
    blocked_reasons: Vec<crate::AfterQueueBlockReason>,
}

impl AfterQueueRuntime {
    fn snapshot(&self) -> crate::AfterQueueState {
        crate::AfterQueueState {
            action: self.action,
            countdown_secs: self.countdown_secs,
            blocked_reasons: self.blocked_reasons.clone(),
        }
    }

    fn clear_countdown(&mut self) -> bool {
        let had_deadline = self.countdown_deadline.take().is_some();
        let had_secs = self.countdown_secs.take().is_some();
        had_deadline || had_secs
    }
}

/// 计算当前本地时间下生效的并发上限与全局限速。
pub(super) fn effective_limits(settings: &Settings) -> crate::EffectiveLimits {
    settings
        .schedule
        .effective_now(settings.max_concurrent, settings.download_limit)
}

/// 任务通过已连接浏览器扩展获取的纯内存普通窗口 Cookie。
#[derive(Debug, Clone)]
struct ExtensionTaskCookies {
    site: String,
    authorized_https: bool,
    cookies: Vec<solen_plugin::Cookie>,
}

/// 待通过扩展查询站点 Cookie 的归属目标（手动任务请求、静默自动预取或插件纯内存会话）。
#[derive(Debug)]
enum CookieQueryTarget {
    Task(TaskId),
    AutoTask {
        task_id: TaskId,
        waiter: Option<oneshot::Sender<bool>>,
    },
    Plugin {
        plugin_id: String,
        hosts: Vec<solen_plugin::HostPattern>,
    },
}

/// 待通过已连接浏览器扩展查询的站点 Cookie 请求。
#[derive(Debug)]
struct PendingCookieQuery {
    query: crate::ExtensionCookieQuery,
    target: CookieQueryTarget,
    dispatched_at: Option<Instant>,
    dispatched_pollers: HashSet<String>,
    expected_pollers: usize,
    responded_empty_pollers: HashSet<String>,
    anonymous_empty_replies: usize,
}

impl PendingCookieQuery {
    /// 记录一次空/未命中回传（按 `poller_id` 去重），返回是否仍有其他活跃浏览器尚未回报。
    fn record_miss_and_should_wait(&mut self, poller_id: Option<&str>) -> bool {
        if let Some(pid) = poller_id.filter(|s| !s.is_empty()) {
            self.responded_empty_pollers.insert(pid.to_owned());
        } else {
            self.anonymous_empty_replies += 1;
        }
        let distinct = self.responded_empty_pollers.len() + self.anonymous_empty_replies;
        self.expected_pollers > 1 && distinct < self.expected_pollers
    }
}

/// 内存中最多保留的待查扩展 Cookie 请求数量。
const MAX_PENDING_COOKIE_QUERIES: usize = 64;

/// 单次 `hello`/`ping` 交换中最多内联下发的站点 Cookie 查询条数（确保总耗时远低于扩展 3s 超时）。
const MAX_INLINE_COOKIE_BATCH: usize = 2;

/// 单次 `poll_host_queries` 推送周期最多下发的查询条数。
const MAX_PUSH_COOKIE_BATCH: usize = 4;

/// 同一条待查询请求在未收到回传前的最小内联重派间隔。
const INLINE_COOKIE_REDISPATCH: Duration = Duration::from_secs(5);

/// 活跃扩展 `cookie_push` 监听者的最大心跳容忍窗口（大于单次 5s 长轮询间隔）。
const COOKIE_POLLER_TTL: Duration = Duration::from_secs(15);

/// 粘贴链接准备/解析阶段静默预取普通窗口 Cookie 的超时上限（本机实测 ~20ms，超时立即放行不阻塞）。
const AUTO_COOKIE_PREFETCH_TIMEOUT: Duration = Duration::from_millis(800);

/// 一个在做种的任务的控制。
struct SeedControl {
    cancel: CancellationToken,
    /// 用户停止了做种（[`Handle::stop_seeding`]）：停下后不再做种，即使停的期间应用正在退出
    by_user: Arc<AtomicBool>,
    /// 停下了（进度与「不再做种」已写进存储、已撤登记）时为 true
    ended: watch::Receiver<bool>,
}

/// 任务服务：持有运行时，负责关闭与释放；对任务与设置的操作都在 [`Handle`] 上，服务可直接当它用。不能在 tokio
/// 运行时里释放：释放时要在自己的运行时上等任务停下（见 [`Service::close`]）。
pub struct Service {
    handle: Handle,
    /// 只在释放时取走（释放要按值关闭运行时）
    runtime: Option<Runtime>,
}

/// 任务服务的操作入口：可克隆，可跨线程用。服务（[`Service`]）关闭之后新建与继续报 [`Error::Closed`]，释放之后在
/// 运行时里做的操作（返回句柄的那些）不再有结果。
#[derive(Clone)]
pub struct Handle {
    shared: Arc<Shared>,
}

impl std::ops::Deref for Service {
    type Target = Handle;

    fn deref(&self) -> &Handle {
        &self.handle
    }
}

impl Service {
    /// 用 `store` 建服务，HTTP 同时最多 `max_requests` 个请求（见 [`hs_m3u8_core::Engine::new`]），BT 会话连
    /// `network`，PikPak 的接口在 `pikpak`（官方的为 [`pikpak::Endpoints::official`]）；返回服务与第一个订阅的事件
    /// 接收端（另见 [`Handle::subscribe`]）。上次退出时还标着运行中、准备中的任务改为暂停；其中 BT 任务存的续传数据
    /// 改为不可信（可能比磁盘上的多），下次继续时先整体校验已下的文件。停下等用户的任务照旧等着，可选项要
    /// [`Handle::resume`] 重新准备才有（磁力任务选文件的由存着的种子信息得出，随后以 [`Event::Stage`] 报来）。
    pub fn new(
        mut store: Store,
        max_requests: NonZeroUsize,
        network: TorrentNetwork,
        _pikpak: pikpak::Endpoints,
        plugins: PluginConfig,
    ) -> Result<(Service, Events), Error> {
        let tx = store.transaction()?;
        store::pause_interrupted(&tx)?;
        let private_tasks = store::restore_video_selection(&tx)?;
        let clean_legacy = crate::legacy::settle(&tx, plugins.legacy.as_deref())?;
        let settings = store::settings(&tx)?;
        let plugin_rows = store::plugins(&tx)?;
        let site_plugins = store::site_plugins(&tx)?;
        let plugin_repos = store::plugin_repos(&tx)?;
        let tasks = store::list(&tx)?;
        let seeding: Vec<TaskId> = tasks
            .iter()
            .filter(|task| task.seeding)
            .map(|task| task.id)
            .collect();
        let initial_pending_account_owners: HashMap<TaskId, String> = tasks
            .iter()
            .filter_map(|task| {
                if task.spec.pending().is_some()
                    && task.plugin_account.is_some()
                    && let Some(wait) = &task.account_wait
                {
                    Some((task.id, wait.plugin.clone()))
                } else {
                    None
                }
            })
            .collect();
        // 完成了的网页视频任务的任务目录与核验目录：完成时写存储没成、事后补写的，或写进后、删之前退出的，留到这里删
        let finished_web: Vec<(TaskId, String, Option<String>, Option<PathBuf>)> = tasks
            .into_iter()
            .filter_map(|task| {
                if task.status != Status::Done {
                    return None;
                }
                let web = task.spec.web()?;
                Some((
                    task.id,
                    web.plugin.clone(),
                    task.plugin_account,
                    task.work_dir,
                ))
            })
            .collect();
        tx.commit()?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("solen-engine")
            .build()
            .map_err(|cause| Error::Io {
                action: crate::IoAction::Start,
                path: "Tokio".into(),
                cause,
            })?;
        let engine = {
            let _entered = runtime.enter();
            Engine::new(max_requests)
        };
        let events = Outbox::default();
        events.record_log(
            "service",
            &format!(
                "started solen={} commit={} platform={}/{}",
                env!("CARGO_PKG_VERSION"),
                crate::diagnostics::BUILD_COMMIT,
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        );
        let receiver = events.subscribe();
        let schedule_wake = events.schedule_wake();
        let plugins = plugins::Plugins::new(
            plugins,
            plugin_rows,
            site_plugins,
            plugin_repos,
            &settings.proxy,
            effective_limits(&settings)
                .download_limit
                .map(NonZeroU64::get),
        )?;
        let data_root = store.path().and_then(Path::parent).map(Path::to_path_buf);
        let transcode_data_dir = data_root.clone().unwrap_or_else(|| {
            std::env::temp_dir().join(format!("solen-transcode-{}", std::process::id()))
        });
        let image_cache_dir = data_root
            .as_deref()
            .map(|dir| dir.join("cache").join("images"));
        let probe_dir = data_root
            .as_deref()
            .map(|dir| dir.join("tmp").join("magnet"))
            .unwrap_or_else(|| std::env::temp_dir().join("solen-magnet"));
        let public_cache = data_root.map(|dir| dir.join("public_trackers.txt"));
        let shared = Arc::new(Shared {
            engine,
            max_requests,
            store: Mutex::new(store),
            closed: AtomicBool::new(false),
            running: Mutex::new(HashMap::new()),
            discarding: Mutex::new(HashSet::new()),
            appending_subtitles: Mutex::new(HashSet::new()),
            redownloading: Mutex::new(HashSet::new()),
            unsaved: Mutex::new(HashMap::new()),
            unsaved_checksums: Mutex::new(HashMap::new()),
            tracker: TaskTracker::new(),
            events,
            serials: AtomicU64::new(0),
            offers: Mutex::new(HashMap::new()),
            pages: pages::Pages::new(usize::from(settings.web_pages)),
            retired: Mutex::new(HashMap::new()),
            bt: Arc::new(Bt::new(
                network,
                settings.upload_limit,
                settings.torrent_proxy.clone(),
                settings.torrent_port,
                settings.dht_bootstrap_nodes.clone(),
                probe_dir,
                public_cache,
            )),
            stream: crate::stream::StreamServer::new(),
            toolbox: Arc::new(crate::toolbox::ToolboxManager::new()),
            data_dir: transcode_data_dir,
            transcode: Arc::new(transcode::TranscodeRuntime::new()),
            transcode_task: Mutex::new(None),
            postprocess: Arc::new(postprocess::PostprocessRuntime::new()),
            postprocess_task: Mutex::new(None),
            public_fetch: Mutex::new(None),
            dht_save: Mutex::new(None),
            plugin_startup: Mutex::new(None),
            proxy_probe: Mutex::new(None),
            proxy_changed: Arc::new(Notify::new()),
            runtime: runtime.handle().clone(),
            seeding: watch::Sender::new(settings.seeding),
            language: watch::Sender::new(settings.language),
            seeders: Mutex::new(HashMap::new()),
            mcp_create_gate: tokio::sync::Mutex::new(()),
            follow_check_gate: tokio::sync::Mutex::new(()),
            follow_poll_task: Mutex::new(None),
            plugins,
            plugin_flows: plugin_accounts::PluginFlows::new(),
            bulk_downloads: places::BulkDownloadRegistry::new(),
            video_catalog_cache: Mutex::new((0, BTreeMap::new())),
            image_proxy: Arc::new(crate::image_proxy::ImageProxy::new(image_cache_dir)),
            speed: Arc::new(speed::SpeedManager::new()),
            speed_task: Mutex::new(None),
            schedule_task: Mutex::new(None),
            schedule_wake,
            has_scheduled_tasks: AtomicBool::new(true),
            live_throttling_normal: AtomicBool::new(false),
            after_queue: Mutex::new(AfterQueueRuntime::default()),
            checksums: Mutex::new(HashMap::new()),
            ephemeral_headers: Mutex::new(
                private_tasks
                    .into_iter()
                    .map(|id| (id, Vec::new()))
                    .collect(),
            ),
            incognito_batches: Mutex::new(HashSet::new()),
            ephemeral_batch_headers: Mutex::new(HashMap::new()),
            ephemeral_filenames: Mutex::new(HashMap::new()),
            browser_connections: Mutex::new(HashMap::new()),
            browser_registrations: Mutex::new(None),
            extension_cookies: Mutex::new(HashMap::new()),
            scoped_cookies: Mutex::new(HashMap::new()),
            pending_cookie_queries: Mutex::new(BTreeMap::new()),
            cookie_query_notify: Arc::new(Notify::new()),
            cookie_pollers: Mutex::new(HashMap::new()),
            cookie_query_seq: AtomicU64::new(1),
            batch_probers: Mutex::new(HashMap::new()),
            logging_out_accounts: Mutex::new(HashSet::new()),
            batch_probe_permits: Arc::new(tokio::sync::Semaphore::new(
                batches::BATCH_PROBE_CONCURRENCY,
            )),
            prepare_permits: Arc::new(tokio::sync::Semaphore::new(8)),
            video_choices: Mutex::new(HashMap::new()),
            private_pairs: Mutex::default(),
            private_videos: Mutex::new(HashMap::new()),
            browsing_pages: Mutex::new(HashSet::new()),
            unconfirmed_sources: Mutex::new(HashMap::new()),
            verified_file_resumes: Mutex::new(HashMap::new()),
            redownload_presets: Mutex::new(HashMap::new()),
            pending_entries: Mutex::new(HashMap::new()),
            pending_account_owners: Mutex::new(initial_pending_account_owners),
        });
        let service = Service {
            handle: Handle { shared },
            runtime: Some(runtime),
        };
        {
            let _entered = service.runtime().enter();
            let startup = service.shared.clone().plugins_on_start(clean_legacy);
            *lock(&service.shared.plugin_startup) =
                Some(AbortOnDropHandle::new(service.runtime().spawn(startup)));
            let weak_speed = Arc::downgrade(&service.shared);
            *lock(&service.shared.speed_task) = Some(AbortOnDropHandle::new(
                service.runtime().spawn(run_speed_allocator(weak_speed)),
            ));
            let weak_schedule = Arc::downgrade(&service.shared);
            *lock(&service.shared.schedule_task) = Some(AbortOnDropHandle::new(
                service.runtime().spawn(run_scheduler(weak_schedule)),
            ));
            service.shared.recover_transcode_on_start();
            service.shared.recover_postprocess_on_start();
            let weak_transcode = Arc::downgrade(&service.shared);
            *lock(&service.shared.transcode_task) = Some(AbortOnDropHandle::new(
                service
                    .runtime()
                    .spawn(transcode::run_transcode_queue(weak_transcode)),
            ));
            let weak_postprocess = Arc::downgrade(&service.shared);
            *lock(&service.shared.postprocess_task) = Some(AbortOnDropHandle::new(
                service
                    .runtime()
                    .spawn(postprocess::run_pipeline_queue(weak_postprocess)),
            ));
            let weak_follow = Arc::downgrade(&service.shared);
            *lock(&service.shared.follow_poll_task) = Some(AbortOnDropHandle::new(
                service
                    .runtime()
                    .spawn(run_followed_works_poller(weak_follow)),
            ));
            service.shared.speed.notify();
            let shared = service.shared.clone();
            service.shared.tracker.spawn(async move {
                for (tid, plugin_id, account_id, work_dir) in finished_web {
                    shared
                        .clean_web_plugin_artifacts(&plugin_id, account_id.as_deref(), tid)
                        .await;
                    let Some(work_dir) = work_dir else {
                        continue;
                    };
                    // 这期间移除了那个任务、又新建了同一输出的任务时，目录是新任务的
                    let taken = shared.write(|tx| {
                        Ok(store::list(tx)?.iter().any(|task| {
                            task.status != Status::Done
                                && task.work_dir.as_deref() == Some(work_dir.as_path())
                        }))
                    });
                    let removed = match taken {
                        Ok(true) => continue,
                        Ok(false) => web_task::remove_work_dir(&work_dir).await,
                        Err(error) => Err(error),
                    };
                    if let Err(error) = removed {
                        shared.events.send(Event::Orphaned {
                            paths: vec![work_dir],
                            reason: error.to_string(),
                        });
                    }
                }
            });
        }
        // 上次退出时还在做种的接着做；开始不了的与做种中途开始不了的一样，以做种停了报出、记为不再做种（可再点做种）
        {
            let _entered = service.runtime().enter();
            for id in seeding {
                if let Err(error) = service.shared.start_seeding(id) {
                    let cleared = service.shared.change(|tx| {
                        store::set_seeding_task(tx, id, false)?;
                        store::get(tx, id)?.ok_or(Error::NotFound(id))
                    });
                    service.shared.events.send(Event::SeedingEnded {
                        id,
                        end: SeedEnd::Failed(error.to_string()),
                        unsaved: cleared.err().map(|error| error.to_string()),
                    });
                }
            }
        }
        service.shared.restore_offers();
        service.shared.restore_batch_probers();
        Ok((service, receiver))
    }

    /// 退出前停下所有任务：不再开始任务（新建与继续报 [`Error::Closed`]），取消运行中的，最多等 2 秒让它们与放弃等
    /// 收尾任务做完、写进结束状态，再补写没写进去的；建过 BT 会话时记下它的监听端口与 DHT 状态，会话随之关闭（向
    /// tracker 报告停止最多再等 2 秒）。返回补写与记下会话状态的结果。没来得及停下的与补写不进的，存储里还是运行中，
    /// 下次打开时按暂停处理。不能在 tokio 运行时里调用。
    pub fn close(&self) -> Result<(), Error> {
        {
            let _store = lock(&self.shared.store);
            self.shared.closed.store(true, Ordering::Relaxed);
            self.shared.cookie_query_notify.notify_waiters();
            for running in lock(&self.shared.running).values_mut() {
                running.closing = match &running.control {
                    Control::Prepare(cancel) | Control::Replace { cancel, .. } => {
                        !cancel.is_cancelled()
                    }
                    _ => true,
                };
                running.control.cancel();
            }
            // 停下做种；存储里照旧记着在做种，下次打开接着做
            for seeder in lock(&self.shared.seeders).values() {
                seeder.cancel.cancel();
            }
            for (_, cancel) in lock(&self.shared.checksums).values() {
                cancel.cancel();
            }
        }
        self.shared.cancel_all_batch_probers();
        self.shared.bulk_downloads.cancel_all();
        self.shared.toolbox.cancel_all_and_close();
        // 进行中的插件安装或换版本：已下的包与依赖库留着下次续传
        self.shared.plugins.cancel_all_jobs();
        drop(lock(&self.shared.public_fetch).take());
        drop(lock(&self.shared.dht_save).take());
        drop(lock(&self.shared.plugin_startup).take());
        drop(lock(&self.shared.speed_task).take());
        drop(lock(&self.shared.schedule_task).take());
        drop(lock(&self.shared.transcode_task).take());
        drop(lock(&self.shared.postprocess_task).take());
        // 先停调度循环再取消在途转码、多步流水线与探活，杜绝退出瞬间派发出孤儿外部子进程
        self.shared.transcode.cancel_all();
        self.shared.postprocess.cancel_all();
        drop(lock(&self.shared.proxy_probe).take());
        let runtime = self.runtime.as_ref().expect("运行时只在释放时取走");
        runtime.block_on(self.shared.cancel_all_plugin_flows());
        let tracker = &self.shared.tracker;
        tracker.close();
        let _timed_out =
            runtime.block_on(async { tokio::time::timeout(CLOSE_TIMEOUT, tracker.wait()).await });
        let runners = self.shared.plugins.take_runners();
        runtime.block_on(async {
            let mut set = tokio::task::JoinSet::new();
            for runner in runners {
                set.spawn(async move {
                    runner.stop_workers().await;
                });
            }
            while set.join_next().await.is_some() {}
        });
        let flushed = self.flush();
        lock(&self.shared.video_choices).clear();
        lock(&self.shared.private_videos).clear();
        lock(&self.shared.private_pairs).clear();
        lock(&self.shared.ephemeral_headers).clear();
        lock(&self.shared.incognito_batches).clear();
        lock(&self.shared.ephemeral_batch_headers).clear();
        lock(&self.shared.ephemeral_filenames).clear();
        lock(&self.shared.extension_cookies).clear();
        lock(&self.shared.scoped_cookies).clear();
        lock(&self.shared.pending_cookie_queries).clear();
        lock(&self.shared.cookie_pollers).clear();
        lock(&self.shared.unconfirmed_sources).clear();
        lock(&self.shared.verified_file_resumes).clear();
        lock(&self.shared.redownload_presets).clear();
        lock(&self.shared.pending_entries).clear();
        lock(&self.shared.pending_account_owners).clear();
        self.shared.stream.close();
        let saved = match self.shared.bt.close() {
            Ok(Some(state)) => self
                .shared
                .write(|tx| store::set_torrent_session(tx, &state)),
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        flushed.and(saved)
    }
}

impl Handle {
    fn runtime(&self) -> &tokio::runtime::Handle {
        &self.shared.runtime
    }

    /// 零音视频流量探测已完成点播视频在来源清单中可追加的字幕轨列表（视频数据网络请求严格为 0 字节）。
    pub fn probe_appendable_subtitles(
        &self,
        id: TaskId,
    ) -> JoinHandle<Result<Vec<AppendableSubtitleTrack>, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.probe_appendable_subtitles(id).await })
    }

    /// 对身份可核实的已完成点播视频零视频流量追加/补齐字幕轨（视频数据网络请求严格为 0 字节）。
    pub fn append_subtitles(
        &self,
        id: TaskId,
        request: AppendSubtitles,
    ) -> JoinHandle<Result<AppendSubtitlesOutcome, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.append_subtitles(id, request).await })
    }

    /// 对已完成但缺少 `MediaSummary` 的普通直链音视频文件（`Kind::File`）执行零网络流量离线探测回填并持久化。
    pub fn backfill_file_media_summary(
        &self,
        id: TaskId,
    ) -> JoinHandle<Result<Option<Task>, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.backfill_file_media_summary(id).await })
    }

    /// 订阅事件：之后发生的事件各订阅方都收到一份；释放接收端即退订。
    pub fn subscribe(&self) -> Events {
        self.shared.events.subscribe()
    }

    /// 把粘贴的文字 `text` 拆成一条或多条（见 [`intake::split`]），每条建一个还没定下的任务、存到 `folder` 并开始
    /// 准备；`at` 为新建时间（Unix 秒）。返回各行的结果：建出的任务（准备中），或这一行没建成的原因；整段不收时只有
    /// 一项。返回的句柄在任何执行器上都可等待。
    pub fn paste(
        &self,
        text: &str,
        folder: &Path,
        at: i64,
    ) -> JoinHandle<Vec<Result<Task, Rejected>>> {
        self.paste_with_categorize(text, folder, at, true)
    }

    /// 同 [`Handle::paste`]，并显式指定是否允许按「按类型分目录」自动归入子目录。
    pub fn paste_with_categorize(
        &self,
        text: &str,
        folder: &Path,
        at: i64,
        auto_categorize: bool,
    ) -> JoinHandle<Vec<Result<Task, Rejected>>> {
        self.paste_with_proxy(text, folder, at, auto_categorize, Default::default())
    }

    /// 在首次识别链接之前为本次粘贴的任务指定连接方式。
    pub fn paste_with_proxy(
        &self,
        text: &str,
        folder: &Path,
        at: i64,
        auto_categorize: bool,
        proxy: crate::TaskProxy,
    ) -> JoinHandle<Vec<Result<Task, Rejected>>> {
        self.paste_with_postprocess(text, folder, at, auto_categorize, proxy, None)
    }

    /// 在首次识别链接之前为本次粘贴的任务同时指定连接方式与下载后处理策略。
    pub fn paste_with_postprocess(
        &self,
        text: &str,
        folder: &Path,
        at: i64,
        auto_categorize: bool,
        proxy: crate::TaskProxy,
        postprocess: Option<crate::TaskPostprocessBinding>,
    ) -> JoinHandle<Vec<Result<Task, Rejected>>> {
        let (shared, text, folder) = (self.shared.clone(), text.to_owned(), folder.to_path_buf());
        self.runtime().spawn(async move {
            let lines = match intake::split(&text, &folder) {
                Ok(lines) => lines,
                Err(reason) => {
                    return vec![Err(Rejected {
                        text,
                        reason: Box::new(reason),
                    })];
                }
            };
            let mut results = Vec::with_capacity(lines.len());
            for line in lines {
                results.push(match line {
                    Ok(intake) => {
                        let text = intake.url.to_string();
                        shared
                            .add_with_categorize_and_postprocess(
                                intake,
                                at,
                                auto_categorize,
                                proxy.clone(),
                                postprocess.clone(),
                            )
                            .await
                            .map_err(|reason| Rejected {
                                text,
                                reason: Box::new(reason),
                            })
                    }
                    Err(rejected) => Err(rejected),
                });
            }
            results
        })
    }

    /// 按拆好的一条 `intake` 建一个还没定下的任务并开始准备，返回存进存储的任务（准备中）；`at` 为新建时间（Unix
    /// 秒）。之后服务自己往下走：认地址、解析、取种子信息、在内置网页里找流，到要用户决定的一步停下等（[`Status::Waiting`]，可选项见
    /// [`Handle::stage`]，选择经 [`Handle::choose`]），都定了即定下是哪种任务并开始下载；每一步以 [`Event`] 报来。
    /// 保存目录不是绝对路径时报 [`Error::RelativeFolder`]，请求头不合要求、磁力链接用不了、种子文件不是种子时报 [`Error::InvalidInput`]，种子文件
    /// 读不出时报 [`Error::Io`]，种子已在某个任务里时报 [`Error::TorrentTaken`]，正在退出时报 [`Error::Closed`]。
    /// 返回的句柄在任何执行器上都可等待。
    pub fn add(&self, intake: Intake, at: i64) -> JoinHandle<Result<Task, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.add(intake, at).await })
    }

    /// 原子附带自定义文件名、代理、单任务限速与初始暂停状态创建任务（供外部 RPC 兼容层在首次探测前生效）。
    pub fn add_with_options(
        &self,
        intake: Intake,
        options: AddOptions,
        at: i64,
    ) -> JoinHandle<Result<Task, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.add_with_options(intake, options, at).await })
    }

    /// 接收浏览器扩展交接的单条下载并开始准备：保留来源浏览器与来源网页，私密窗口（`incognito`）的敏感请求头
    /// 仅保存在内存用于当次传输，严禁持久化写入任务库、日志或事件。
    pub fn add_from_browser(
        &self,
        submission: crate::BrowserSubmission,
        at: i64,
    ) -> JoinHandle<Result<Task, Error>> {
        self.add_from_browser_until(submission, at, None)
    }

    /// 交接期限包含等待运行时与任务库写锁的时间。到期后回滚建单，由浏览器继续下载。
    pub fn add_from_browser_until(
        &self,
        submission: crate::BrowserSubmission,
        at: i64,
        expires_at: Option<std::time::SystemTime>,
    ) -> JoinHandle<Result<Task, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.add_from_browser(submission, at, expires_at).await })
    }

    /// 记录某浏览器扩展的一次活跃连接（版本号与 Unix 秒），并通知界面与控制协议刷新状态。
    pub fn record_browser_connection(
        &self,
        browser: crate::BrowserKind,
        version: String,
        last_seen: i64,
    ) {
        self.record_browser_connection_with_capabilities(browser, version, None, None, last_seen);
    }

    /// 记录某浏览器扩展的一次活跃连接及其协议能力协商结果（`protocol_version` / `site_cookies` 为 `None` 且版本未变时沿用上次握手结果）。
    /// 返回该浏览器当前是否满足最低版本且支持 `site_cookies` 能力。
    pub fn record_browser_connection_with_capabilities(
        &self,
        browser: crate::BrowserKind,
        version: String,
        protocol_version: Option<u32>,
        site_cookies: Option<bool>,
        last_seen: i64,
    ) -> bool {
        let effective_site_cookies = {
            let mut conns = lock(&self.shared.browser_connections);
            let prev = conns.get(&browser).filter(|c| c.version == version);
            let proto = protocol_version.unwrap_or_else(|| prev.map_or(1, |c| c.protocol_version));
            let cookies_cap = site_cookies.unwrap_or_else(|| prev.is_some_and(|c| c.site_cookies));
            let usable = cookies_cap
                && !crate::browser::is_extension_version_outdated(
                    &version,
                    crate::MIN_EXTENSION_VERSION,
                );
            conns.insert(
                browser,
                crate::BrowserConnection {
                    version,
                    last_seen,
                    protocol_version: proto,
                    site_cookies: cookies_cap,
                },
            );
            usable
        };
        self.shared.events.send(Event::BrowserChanged);
        effective_site_cookies
    }

    /// 当前是否已连接至少一个支持按站点授权读取普通窗口 Cookie 的浏览器扩展（`>= v0.8.0`）。
    pub fn has_site_cookie_extension(&self) -> bool {
        self.shared.has_site_cookie_extension()
    }

    /// 该任务是否为私密/无痕窗口来源任务（禁止读取或共享浏览器登录信息）。
    pub fn is_ephemeral_task(&self, id: TaskId) -> bool {
        self.shared.is_ephemeral(id)
    }

    /// 为非无痕 HTTP(S) 任务 `id` 发起一次普通窗口站点 Cookie 授权读取请求（仅驻留内存，绝不落盘）。
    pub fn request_extension_cookies(
        &self,
        id: TaskId,
    ) -> Result<crate::ExtensionCookieQuery, Error> {
        if self.shared.is_ephemeral(id) {
            return Err(Error::InvalidInput(
                "私密窗口的任务不读取或共享浏览器登录信息".to_owned(),
            ));
        }
        if !self.shared.has_site_cookie_extension() {
            return Err(Error::InvalidInput(
                "未连接支持站点登录授权的浏览器扩展（需 v0.8.0 及以上）".to_owned(),
            ));
        }
        let task = self.task(id)?;
        if matches!(task.status, Status::Done | Status::DiscardUnfinished) {
            return Err(Error::InvalidInput(format!("{id}当前状态不需要登录信息")));
        }
        let site = crate::browser::cookie_auth_site_label(&task.spec.url).ok_or_else(|| {
            Error::InvalidInput("仅支持为 HTTP(S) 网址获取站点登录信息".to_owned())
        })?;
        let seq = self.shared.cookie_query_seq.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("solen-cookie-{seq}");
        let query = crate::ExtensionCookieQuery {
            request_id: request_id.clone(),
            task_id: id,
            site: site.clone(),
            url: task.spec.url.clone(),
            source_url: task.spec.source_page.clone(),
        };
        {
            let mut pending = lock(&self.shared.pending_cookie_queries);
            pending.retain(|_, entry| {
                !matches!(entry.target, CookieQueryTarget::Task(existing_id) if existing_id == id)
            });
            while pending.len() >= MAX_PENDING_COOKIE_QUERIES {
                let Some(oldest_key) = pending.keys().next().cloned() else {
                    break;
                };
                pending.remove(&oldest_key);
            }
            let expected_pollers = self.shared.live_cookie_poller_count();
            pending.insert(
                request_id.clone(),
                PendingCookieQuery {
                    query: query.clone(),
                    target: CookieQueryTarget::Task(id),
                    dispatched_at: None,
                    dispatched_pollers: HashSet::new(),
                    expected_pollers,
                    responded_empty_pollers: HashSet::new(),
                    anonymous_empty_replies: 0,
                },
            );
        }
        self.shared.cookie_query_notify.notify_waiters();
        self.shared.events.send(Event::ExtensionCookieState {
            id,
            state: crate::ExtensionCookieState::Requested { request_id, site },
        });
        self.shared.events.send(Event::BrowserChanged);
        Ok(query)
    }

    /// 供 Native Messaging `cookie_push` 通道长轮询等待新 Cookie 查询（在服务 Tokio 运行时内执行）：
    /// - 收到新查询时毫秒级返回 `Some(queries)`；
    /// - 服务正在退出时立即返回 `None`，使宿主桥接进程迅速退出、绝不阻塞 Windows 更新；
    /// - 空闲超时返回 `Some(Vec::new())` 供下一轮续轮询。
    pub fn poll_extension_cookie_queries(
        &self,
        poller_id: String,
        max_wait: Duration,
    ) -> JoinHandle<Option<Vec<crate::ExtensionCookieQuery>>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            if shared.closed.load(Ordering::Relaxed) {
                return None;
            }
            shared.touch_cookie_poller(&poller_id);
            let immediate = shared.take_queries_for_poller(&poller_id);
            if !immediate.is_empty() {
                return Some(immediate);
            }
            let notified = shared.cookie_query_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if shared.closed.load(Ordering::Relaxed) {
                return None;
            }
            let immediate = shared.take_queries_for_poller(&poller_id);
            if !immediate.is_empty() {
                return Some(immediate);
            }
            tokio::select! {
                () = notified => {}
                () = tokio::time::sleep(max_wait) => {}
            }
            if shared.closed.load(Ordering::Relaxed) {
                return None;
            }
            shared.touch_cookie_poller(&poller_id);
            Some(shared.take_queries_for_poller(&poller_id))
        })
    }

    /// 扩展推送通道主动关闭时注销对应监听者，避免后续任务误等已退出浏览器。
    pub fn unregister_cookie_poller(&self, poller_id: &str) {
        lock(&self.shared.cookie_pollers).remove(poller_id);
    }

    /// 取出当前需要随 `hello` / `ping` 内联下发给扩展的待查站点 Cookie 请求（每次最多 `MAX_INLINE_COOKIE_BATCH` 条，避免单次交换超时）。
    pub fn take_inline_extension_cookie_queries(&self) -> Vec<crate::ExtensionCookieQuery> {
        let now = Instant::now();
        let mut pending = lock(&self.shared.pending_cookie_queries);
        let mut out = Vec::new();
        for entry in pending.values_mut() {
            if matches!(entry.target, CookieQueryTarget::AutoTask { .. }) {
                continue;
            }
            if out.len() >= MAX_INLINE_COOKIE_BATCH {
                break;
            }
            let ready = entry
                .dispatched_at
                .is_none_or(|at| now.saturating_duration_since(at) >= INLINE_COOKIE_REDISPATCH);
            if ready {
                entry.dispatched_at = Some(now);
                out.push(entry.query.clone());
            }
        }
        out
    }

    /// 处理扩展回传的站点 Cookie 读取结果（仅驻留内存，严禁落盘，成功获取有效 Cookie 后自动恢复任务或唤醒自动预取）。
    pub fn complete_extension_cookie_query(
        &self,
        result: crate::ExtensionCookieResult,
    ) -> Result<(), Error> {
        self.complete_extension_cookie_query_from_poller(result, None)
    }

    /// 带来源监听者标识 `poller_id` 处理扩展回传的站点 Cookie 读取结果：
    /// 在多浏览器并发广播场景下按 `poller_id` 去重空回传，绝不因首个未登录浏览器的空/失败回传提前短路已登录浏览器。
    pub fn complete_extension_cookie_query_from_poller(
        &self,
        result: crate::ExtensionCookieResult,
        poller_id: Option<&str>,
    ) -> Result<(), Error> {
        // 先处理准备/解析阶段发起的静默自动预取：首个非空有效结果立即落入内存并唤醒；全空/失败达活跃浏览器数后立即放行。
        let auto_query_info = {
            let pending = lock(&self.shared.pending_cookie_queries);
            pending
                .get(&result.request_id)
                .and_then(|entry| match &entry.target {
                    CookieQueryTarget::AutoTask { task_id, .. } => {
                        Some((*task_id, entry.query.clone()))
                    }
                    _ => None,
                })
        };
        if let Some((task_id, query)) = auto_query_info {
            let validated =
                if !self.shared.is_ephemeral(task_id) && result.ok && result.status == "granted" {
                    crate::browser::validate_and_convert_extension_cookies(
                        &query.url,
                        query.source_url.as_ref(),
                        &result,
                    )
                    .ok()
                    .filter(|(_, _, cookies)| !cookies.is_empty())
                } else {
                    None
                };
            if let Some((site, _, cookies)) = validated {
                let still_alive = !self.shared.is_ephemeral(task_id)
                    && !lock(&self.shared.discarding).contains(&task_id)
                    && self.task(task_id).is_ok();
                let removed = lock(&self.shared.pending_cookie_queries).remove(&result.request_id);
                if let Some(mut entry) = removed {
                    let applied = if still_alive {
                        lock(&self.shared.extension_cookies).insert(
                            task_id,
                            ExtensionTaskCookies {
                                site,
                                authorized_https: query.url.scheme() == "https",
                                cookies,
                            },
                        );
                        self.shared.events.send(Event::BrowserChanged);
                        true
                    } else {
                        false
                    };
                    if let CookieQueryTarget::AutoTask { waiter, .. } = &mut entry.target
                        && let Some(tx) = waiter.take()
                    {
                        let _ = tx.send(applied);
                    }
                }
            } else {
                let mut pending = lock(&self.shared.pending_cookie_queries);
                let should_wait = pending
                    .get_mut(&result.request_id)
                    .is_some_and(|entry| entry.record_miss_and_should_wait(poller_id));
                if !should_wait
                    && let Some(mut entry) = pending.remove(&result.request_id)
                    && let CookieQueryTarget::AutoTask { waiter, .. } = &mut entry.target
                    && let Some(tx) = waiter.take()
                {
                    let _ = tx.send(false);
                }
            }
            return Ok(());
        }
        if result.code.as_deref() == Some("site-revoked") {
            let revoked_site = result
                .site
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(site) = revoked_site {
                self.clear_extension_cookies(Some(site));
            }
        }
        if result.status == "authorization-required" {
            let found = lock(&self.shared.pending_cookie_queries)
                .get(&result.request_id)
                .and_then(|entry| match &entry.target {
                    CookieQueryTarget::Task(task_id) => {
                        Some((Some(*task_id), None, entry.query.site.clone()))
                    }
                    CookieQueryTarget::Plugin { plugin_id, .. } => {
                        Some((None, Some(plugin_id.clone()), entry.query.site.clone()))
                    }
                    CookieQueryTarget::AutoTask { .. } => None,
                });
            if let Some((task_id, plugin_id, site)) = found {
                let state = crate::ExtensionCookieState::AwaitingApproval {
                    request_id: result.request_id,
                    site,
                };
                if let Some(id) = task_id {
                    self.shared
                        .events
                        .send(Event::ExtensionCookieState { id, state });
                } else if let Some(plugin_id) = plugin_id {
                    self.shared
                        .events
                        .send(Event::PluginExtensionCookieState { plugin_id, state });
                }
            }
            return Ok(());
        }
        // 多浏览器广播下，手动 Task / Plugin 查询收到空或非致命未命中结果时先记录去重计数，仍有活跃浏览器未回报时不提前短路
        let peeked = {
            let pending = lock(&self.shared.pending_cookie_queries);
            pending.get(&result.request_id).map(|entry| {
                let hosts = match &entry.target {
                    CookieQueryTarget::Plugin { hosts, .. } => Some(hosts.clone()),
                    _ => None,
                };
                let task_ephemeral = match &entry.target {
                    CookieQueryTarget::Task(id) => self.shared.is_ephemeral(*id),
                    _ => false,
                };
                (
                    entry.query.clone(),
                    hosts,
                    task_ephemeral,
                    entry.expected_pollers > 1,
                )
            })
        };
        let Some((peek_query, peek_hosts, peek_ephemeral, multi_poller)) = peeked else {
            return Ok(());
        };
        if multi_poller && !peek_ephemeral && result.code.as_deref() != Some("site-revoked") {
            let has_usable_cookies = result.ok
                && result.status == "granted"
                && crate::browser::validate_and_convert_extension_cookies(
                    &peek_query.url,
                    peek_query.source_url.as_ref(),
                    &result,
                )
                .ok()
                .is_some_and(|(_, header, cookies)| match &peek_hosts {
                    Some(hosts) => {
                        let filtered: Vec<solen_plugin::Cookie> = cookies
                            .into_iter()
                            .filter(|c| {
                                let domain = if c.include_subdomains {
                                    format!(".{}", c.domain)
                                } else {
                                    c.domain.clone()
                                };
                                crate::local_cookies::host_matches_patterns(&domain, hosts)
                            })
                            .collect();
                        !places::sanitize_browser_cookies(filtered).is_empty()
                    }
                    None => !cookies.is_empty() || !header.is_empty(),
                });
            if !has_usable_cookies {
                let should_wait = lock(&self.shared.pending_cookie_queries)
                    .get_mut(&result.request_id)
                    .is_some_and(|entry| entry.record_miss_and_should_wait(poller_id));
                if should_wait {
                    return Ok(());
                }
            }
        }
        let Some(entry) = lock(&self.shared.pending_cookie_queries).remove(&result.request_id)
        else {
            return Ok(());
        };
        let query = entry.query;
        let emit_target_state =
            |target: &CookieQueryTarget, state: crate::ExtensionCookieState| match target {
                CookieQueryTarget::Task(task_id) => {
                    self.shared.events.send(Event::ExtensionCookieState {
                        id: *task_id,
                        state,
                    });
                }
                CookieQueryTarget::Plugin { plugin_id, .. } => {
                    self.shared.events.send(Event::PluginExtensionCookieState {
                        plugin_id: plugin_id.clone(),
                        state,
                    });
                }
                CookieQueryTarget::AutoTask { .. } => {}
            };
        if let CookieQueryTarget::Task(task_id) = entry.target
            && self.shared.is_ephemeral(task_id)
        {
            emit_target_state(
                &entry.target,
                crate::ExtensionCookieState::Denied {
                    site: query.site,
                    reason: "私密窗口的任务不接收浏览器登录信息".to_owned(),
                },
            );
            self.shared.events.send(Event::BrowserChanged);
            return Ok(());
        }
        if !result.ok || result.status != "granted" {
            let reason = match result.code.as_deref() {
                Some("user-denied") => "已在浏览器扩展中拒绝本次登录授权".to_owned(),
                Some("site-revoked") => "已撤销该网站的浏览器登录授权".to_owned(),
                Some("incognito-forbidden") => "无痕/私密窗口禁止共享站点登录信息".to_owned(),
                Some("https-downgrade") => "已拦截 HTTPS 到 HTTP 的明文降级传递".to_owned(),
                _ => "未能从浏览器扩展获取该网站的登录信息".to_owned(),
            };
            emit_target_state(
                &entry.target,
                crate::ExtensionCookieState::Denied {
                    site: query.site,
                    reason,
                },
            );
            self.shared.events.send(Event::BrowserChanged);
            return Ok(());
        }
        let (site, cookie_header, cookies) =
            match crate::browser::validate_and_convert_extension_cookies(
                &query.url,
                query.source_url.as_ref(),
                &result,
            ) {
                Ok(parsed) => parsed,
                Err(reason) => {
                    emit_target_state(
                        &entry.target,
                        crate::ExtensionCookieState::Denied {
                            site: query.site,
                            reason,
                        },
                    );
                    self.shared.events.send(Event::BrowserChanged);
                    return Ok(());
                }
            };
        if cookies.is_empty() && cookie_header.is_empty() {
            emit_target_state(&entry.target, crate::ExtensionCookieState::Empty { site });
            self.shared.events.send(Event::BrowserChanged);
            return Ok(());
        }
        match &entry.target {
            CookieQueryTarget::Task(task_id) => {
                let count = cookies.len().max(1);
                lock(&self.shared.scoped_cookies).remove(task_id);
                lock(&self.shared.extension_cookies).insert(
                    *task_id,
                    ExtensionTaskCookies {
                        site: site.clone(),
                        authorized_https: query.url.scheme() == "https",
                        cookies,
                    },
                );
                emit_target_state(
                    &entry.target,
                    crate::ExtensionCookieState::Applied { site, count },
                );
                self.shared.events.send(Event::BrowserChanged);

                // 自动推进/恢复任务：不修改任务库中的持久化请求头，仅靠内存 extension_cookies 生效
                self.resume_with_extension_cookies(*task_id);
            }
            CookieQueryTarget::Plugin { plugin_id, hosts } => {
                let filtered: Vec<solen_plugin::Cookie> = cookies
                    .into_iter()
                    .filter(|c| {
                        let domain = if c.include_subdomains {
                            format!(".{}", c.domain)
                        } else {
                            c.domain.clone()
                        };
                        crate::local_cookies::host_matches_patterns(&domain, hosts)
                    })
                    .collect();
                let clean = places::sanitize_browser_cookies(filtered);
                if clean.is_empty() {
                    emit_target_state(&entry.target, crate::ExtensionCookieState::Empty { site });
                    self.shared.events.send(Event::BrowserChanged);
                    return Ok(());
                }
                let count = clean.len();
                let Some(runner) = self.shared.plugins.runner(plugin_id) else {
                    emit_target_state(
                        &entry.target,
                        crate::ExtensionCookieState::Denied {
                            site,
                            reason: "目标插件当前未启用".to_owned(),
                        },
                    );
                    self.shared.events.send(Event::BrowserChanged);
                    return Ok(());
                };
                runner.set_browser_cookies_with_meta(
                    clean,
                    Some("extension".to_owned()),
                    Some(site.clone()),
                );
                self.shared.plugin_changed(plugin_id);
                emit_target_state(
                    &entry.target,
                    crate::ExtensionCookieState::Applied { site, count },
                );
                self.shared.events.send(Event::BrowserChanged);
            }
            CookieQueryTarget::AutoTask { .. } => {}
        }
        Ok(())
    }

    fn resume_with_extension_cookies(&self, task_id: TaskId) {
        let Ok(task) = self.task(task_id) else {
            return;
        };
        match task.status {
            Status::Waiting(_) => {
                let mut store = lock(&self.shared.store);
                if self.shared.closed.load(Ordering::Relaxed)
                    || lock(&self.shared.discarding).contains(&task_id)
                {
                    return;
                }
                let Ok(tx) = store.transaction() else {
                    return;
                };
                let Ok(applied) = self.shared.apply_unsaved(&tx) else {
                    return;
                };
                let Ok(Some(current)) = store::get(&tx, task_id) else {
                    return;
                };
                if !matches!(current.status, Status::Waiting(_)) {
                    return;
                }
                if current.spec.pending().is_some()
                    && lock(&self.shared.offers).contains_key(&task_id)
                {
                    let _entered = self.runtime().enter();
                    let _ = self.shared.begin_flow(
                        tx,
                        applied,
                        current,
                        prepare::Entry::Headers,
                        false,
                    );
                } else {
                    drop(tx);
                    if lock(&self.shared.offers).remove(&task_id).is_some() {
                        self.shared.events.send(Event::Stage {
                            id: task_id,
                            stage: None,
                        });
                    }
                    let _entered = self.runtime().enter();
                    let _ = self
                        .shared
                        .resume_in(&mut store, task_id, Run::Resume, false);
                }
            }
            Status::Failed(_) | Status::Paused => {
                let logging_in = matches!(
                    lock(&self.shared.running).get(&task_id).map(|r| &r.control),
                    Some(Control::Prepare(_) | Control::Replace { .. })
                );
                if logging_in {
                    self.pause(task_id);
                }
                let _ = self.resume(task_id);
            }
            Status::Preparing
            | Status::Queued
            | Status::Running
            | Status::Done
            | Status::DiscardUnfinished => {}
        }
    }

    /// 返回当前会话在内存中持有扩展授权 Cookie 或待授权请求的去重站点列表（覆盖任务与插件）。
    pub fn active_extension_cookie_sites(&self) -> Vec<String> {
        let mut sites = BTreeSet::new();
        for entry in lock(&self.shared.extension_cookies).values() {
            sites.insert(entry.site.clone());
        }
        for entry in lock(&self.shared.pending_cookie_queries).values() {
            if !matches!(entry.target, CookieQueryTarget::AutoTask { .. }) {
                sites.insert(entry.query.site.clone());
            }
        }
        for plugin in self.plugins() {
            if plugin.browser_cookie_source.as_deref() == Some("extension")
                && let Some(site) = plugin.browser_cookie_site
            {
                sites.insert(site);
            }
        }
        sites.into_iter().collect()
    }

    /// 清除本会话内存中缓存的扩展授权 Cookie 与待授权请求（`site` 为 `None` 时清除全部站点）。
    pub fn clear_extension_cookies(&self, site: Option<&str>) {
        let target = site.map(|s| s.trim().to_ascii_lowercase());
        {
            let mut map = lock(&self.shared.extension_cookies);
            match &target {
                Some(t) => map.retain(|_, entry| entry.site.to_ascii_lowercase() != *t),
                None => map.clear(),
            }
        }
        {
            let mut map = lock(&self.shared.scoped_cookies);
            match &target {
                Some(t) => map.retain(|_, entry| entry.site.to_ascii_lowercase() != *t),
                None => map.clear(),
            }
        }
        let cancelled: Vec<(Option<TaskId>, Option<String>, String)> = {
            let mut pending = lock(&self.shared.pending_cookie_queries);
            let mut removed = Vec::new();
            pending.retain(|_, entry| {
                let drop_it = match &target {
                    Some(t) => entry.query.site.to_ascii_lowercase() == *t,
                    None => true,
                };
                if drop_it {
                    match &entry.target {
                        CookieQueryTarget::Task(id) => {
                            removed.push((Some(*id), None, entry.query.site.clone()));
                        }
                        CookieQueryTarget::Plugin { plugin_id, .. } => {
                            removed.push((None, Some(plugin_id.clone()), entry.query.site.clone()));
                        }
                        CookieQueryTarget::AutoTask { .. } => {}
                    }
                }
                !drop_it
            });
            removed
        };
        // 若插件持有来源为 `"extension"` 的纯内存浏览器 Cookie，按记录的实际授权站点精准同步清理
        let cleared_plugins: Vec<String> = self
            .plugins()
            .into_iter()
            .filter_map(|p| {
                if p.browser_cookie_source.as_deref() != Some("extension") {
                    return None;
                }
                let matches_site = match &target {
                    None => true,
                    Some(t) => p
                        .browser_cookie_site
                        .as_deref()
                        .is_some_and(|s| s.trim().to_ascii_lowercase() == *t),
                };
                matches_site.then_some(p.id)
            })
            .collect();
        for pid in cleared_plugins {
            if let Some(runner) = self.shared.plugins.runner(&pid) {
                runner.clear_browser_cookies();
                self.shared.plugin_changed(&pid);
            }
        }
        for (task_id, plugin_id, removed_site) in cancelled {
            let state = crate::ExtensionCookieState::Denied {
                site: removed_site,
                reason: "已清除本会话的浏览器登录信息".to_owned(),
            };
            if let Some(id) = task_id {
                self.shared
                    .events
                    .send(Event::ExtensionCookieState { id, state });
            } else if let Some(plugin_id) = plugin_id {
                self.shared
                    .events
                    .send(Event::PluginExtensionCookieState { plugin_id, state });
            }
        }
        self.shared.events.send(Event::BrowserChanged);
    }

    /// 通知界面某浏览器交接的下载未能建任务（不建损坏任务，浏览器保留其自身下载）。
    pub fn notify_browser_handoff_failed(&self, browser: crate::BrowserKind, reason: String) {
        self.shared
            .events
            .send(Event::BrowserHandoffFailed { browser, reason });
    }

    /// 返回当前已知的各已安装浏览器状态（Native Messaging 注册状态 + 扩展最近连接）。
    pub fn browser_statuses(&self) -> Vec<crate::BrowserStatus> {
        self.shared.collect_browser_statuses()
    }

    /// 重新检测本机已安装浏览器及其 Native Messaging 注册状态，并通知订阅方。
    pub fn refresh_browser_statuses(
        &self,
        host_exe: &Path,
        data_dir: &Path,
    ) -> Vec<crate::BrowserStatus> {
        let installed = crate::browser::detect_installed_browsers();
        let regs: Vec<(crate::BrowserKind, crate::BrowserRegistration)> = installed
            .into_iter()
            .map(|browser| {
                let reg = crate::browser::inspect_registration(browser, host_exe, data_dir);
                (browser, reg)
            })
            .collect();
        *lock(&self.shared.browser_registrations) = Some(regs);
        self.shared.events.send(Event::BrowserChanged);
        self.shared.collect_browser_statuses()
    }

    /// 为本机全部已安装浏览器自动注册 Native Messaging 清单并更新状态。
    pub fn register_browser_hosts(
        &self,
        host_exe: &Path,
        data_dir: &Path,
    ) -> Vec<crate::BrowserStatus> {
        let regs = crate::browser::register_all_installed(host_exe, data_dir);
        *lock(&self.shared.browser_registrations) = Some(regs);
        self.shared.events.send(Event::BrowserChanged);
        self.shared.collect_browser_statuses()
    }

    /// 为指定浏览器重新注册 Native Messaging 清单并更新全部状态。
    pub fn register_browser_host(
        &self,
        browser: crate::BrowserKind,
        host_exe: &Path,
        data_dir: &Path,
    ) -> Result<Vec<crate::BrowserStatus>, Error> {
        crate::browser::register_native_host(browser, host_exe, data_dir)?;
        Ok(self.refresh_browser_statuses(host_exe, data_dir))
    }

    /// 还没定下的任务 `id` 此刻准备到哪一步，或停下等用户时的可选项。定下了的、暂停或失败的为 None（定下的任务
    /// 到网页里登录的期间除外，见 [`Handle::open_page`]）；停下等用户而
    /// 可选项已不在的（重开应用后，或它停着的网页被宿主关掉了）也为 None，要 [`Handle::resume`] 重新准备。没有这个
    /// 任务时报 [`Error::NotFound`]。
    pub fn stage(&self, id: TaskId) -> Result<Option<Stage>, Error> {
        self.shared.stage(id)
    }

    /// 交上用户对停下等用户的任务 `id` 的选择：任务回到准备中接着走（都定了的随即定下、开始下载），返回准备中的
    /// 任务。任务没在等选择、可选项已不在、`answer` 与在等的对不上、选的不在可选项里、保存目录不是绝对路径时报
    /// [`Error::InvalidInput`]；没有这个任务、正在放弃、正在退出时报 [`Error::NotFound`]、[`Error::Discarding`]、
    /// [`Error::Closed`]。停在网页上等用户的任务换请求头（[`Answer::Headers`]）时，看着网页的那一轮随之作废、网页关掉。
    ///
    /// 登录用的网页开着时的两种回答（[`Answer::LoggedIn`]、[`Answer::SkipLogin`]）交给开着网页的那一轮，由它接着做，
    /// 返回的是此刻的任务（状态还没变；定下的任务到网页里登录时也经这里回答，它的状态是失败，别的回答报
    /// [`Error::Running`]）。
    pub fn choose(&self, id: TaskId, answer: Answer) -> Result<Task, Error> {
        let _entered = self.runtime().enter();
        self.shared.choose(id, answer, None)
    }

    /// 同 [`Handle::choose`]，同时指定本次输出名称。仅用于文件、音视频或种子选项。
    /// `name` 为主名，可带原扩展名。名称无效时返回 [`Error::InvalidInput`]，仍可重新选择。
    pub fn choose_named(&self, id: TaskId, answer: Answer, name: String) -> Result<Task, Error> {
        let _entered = self.runtime().enter();
        self.shared.choose(id, answer, Some(&name))
    }

    /// 把还没定下的磁力 / eD2k / 种子任务 `id` 交给已就绪的 `provides.cloud` 云离线插件，存到建任务时给的保存目录。
    pub fn offload(&self, id: TaskId, provider: crate::CloudProvider) -> Result<Task, Error> {
        let _entered = self.runtime().enter();
        self.shared.offload(id, provider, None, None)
    }

    /// 把还没定下的磁力 / eD2k / 种子任务 `id` 交给指定 `provides.cloud` 插件与可选账号云离线。
    pub fn offload_with_plugin(
        &self,
        id: TaskId,
        plugin_id: &str,
        account_id: Option<&str>,
    ) -> Result<Task, Error> {
        let _entered = self.runtime().enter();
        self.shared.offload(
            id,
            crate::CloudProvider::Plugin,
            Some(plugin_id),
            account_id,
        )
    }

    /// 列出所有已启用且声明了 `provides.cloud` 的插件及其当前账号就绪状态。
    pub fn cloud_plugins(&self) -> Vec<CloudPluginOption> {
        self.shared.cloud_plugins()
    }

    /// 将已有云离线任务（含历史内置 PikPak 迁出后遗留的未完成任务）显式绑定至指定 `provides.cloud` 插件与可选账号，
    /// 保留全部本地分片与数据库进度以便无缝续传（绝不自动移交旧凭据）。
    pub fn bind_cloud_plugin(
        &self,
        id: TaskId,
        plugin_id: &str,
        account_id: Option<&str>,
    ) -> Result<Task, Error> {
        let mut store = lock(&self.shared.store);
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        if lock(&self.shared.discarding).contains(&id) {
            return Err(Error::Discarding(id));
        }
        if lock(&self.shared.running).contains_key(&id) {
            return Err(Error::Running(id));
        }
        let tx = store.transaction()?;
        let applied = self.shared.apply_unsaved(&tx)?;
        let task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
        if task.spec.cloud().is_none() {
            return Err(Error::InvalidInput(
                "仅云离线任务支持绑定云离线插件".to_owned(),
            ));
        }
        let scheme = match task.spec.url.scheme() {
            "ed2k" => solen_plugin::CloudScheme::Ed2k,
            "file" => solen_plugin::CloudScheme::Torrent,
            _ => solen_plugin::CloudScheme::Magnet,
        };
        let (resolved_plugin, resolved_account) =
            self.shared
                .resolve_ready_cloud_plugin_in(&tx, Some(plugin_id), account_id, scheme)?;
        store::bind_cloud_plugin(&tx, id, &resolved_plugin, resolved_account.as_deref())?;
        let updated = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
        self.shared.commit(tx, applied)?;
        self.shared.events.send(Event::Changed {
            task: Box::new(updated.clone()),
        });
        Ok(updated)
    }

    /// 检查旧 `cloud_account` 表中是否仍存有未清除的历史 PikPak 凭据（仅返回布尔值，绝不读取或移交令牌）。
    pub fn has_legacy_pikpak_credentials(&self) -> Result<bool, Error> {
        let mut store = lock(&self.shared.store);
        let tx = store.transaction()?;
        store::has_legacy_pikpak_account(&tx)
    }

    /// 应用户主动请求彻底清除旧 `cloud_account` 表中的历史 PikPak 凭据（含同目录升级备份 `.bak-v*` 中的残留记录）。
    pub fn clear_legacy_pikpak_credentials(&self) -> Result<bool, Error> {
        let db_path = lock(&self.shared.store).path().map(Path::to_path_buf);
        let cleared_main = self.shared.write(store::clear_legacy_pikpak_account)?;
        let cleared_backups = db_path
            .as_deref()
            .is_some_and(store::scrub_legacy_pikpak_in_migration_backups);
        Ok(cleared_main || cleared_backups)
    }

    /// 本机分权 MCP 幂等创建下载任务：
    /// 1. 优先按 `idempotency_key` 核对归一化 URL SHA-256 摘要，相同则返回既有任务，冲突则报错拦截；
    /// 2. 否则按归一化 URL 匹配在途/非终态任务（防止客户端超时重试引发重复建单重下）；
    /// 3. 均未命中时新建任务并落库幂等键摘要映射。
    pub fn mcp_create_download(
        &self,
        raw_url: String,
        folder: Option<PathBuf>,
        filename: Option<String>,
        idempotency_key: Option<String>,
        paused: bool,
    ) -> JoinHandle<Result<McpCreateOutcome, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            let _guard = shared.mcp_create_gate.lock().await;
            let trimmed = raw_url.trim();
            let parsed = if let Some(ed2k) = crate::intake::parse_ed2k_url(trimmed) {
                ed2k
            } else {
                Url::parse(trimmed)
                    .map_err(|err| Error::InvalidInput(format!("链接格式无效：{err}")))?
            };
            let allow_lan = {
                let mut store = lock(&shared.store);
                let tx = store.transaction()?;
                store::settings(&tx)?.mcp_allow_lan
            };
            match parsed.scheme() {
                "http" | "https" => {
                    validate_mcp_download_url(&parsed, allow_lan).await?;
                    // 强制排除已标记为成人的认领插件或成人源实例域名
                    if is_url_claimed_by_adult_plugin(&shared, &parsed) {
                        return Err(Error::InvalidInput(
                            "该链接归属于成人标记插件或成人实例，MCP 已按安全策略排除".to_owned(),
                        ));
                    }
                }
                "magnet" | "ed2k" => {}
                other => {
                    return Err(Error::InvalidInput(format!(
                        "MCP 创建下载仅支持 http、https、magnet 或 ed2k 链接（收到 {other}）"
                    )));
                }
            }
            let normalized = normalize_mcp_url(&parsed);
            let url_sha256 = sha256_hex_str(&normalized);
            let clean_key = idempotency_key
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .map(str::to_owned);
            if let Some(ref key) = clean_key
                && key.len() > 128
            {
                return Err(Error::InvalidInput(
                    "idempotency_key 长度不得超过 128 字节".to_owned(),
                ));
            }
            let now = unix_now();
            // 1. 检查幂等键（强制比对归一化 URL SHA-256 防跨链接串单）与在途同归一化 URL
            let (existing, default_folder) = {
                let mut store = lock(&shared.store);
                let tx = store.transaction()?;
                let settings = store::settings(&tx)?;
                if let Some(ref key) = clean_key
                    && let Some((existing_id, saved_sha256, present)) =
                        store::mcp_idempotency_lookup(&tx, key)?
                {
                    if saved_sha256 != url_sha256 {
                        return Err(Error::InvalidInput(
                            "idempotency_key 已被另一条不同下载链接占用，请为新下载生成新的幂等键"
                                .to_owned(),
                        ));
                    }
                    if present && let Some(task) = store::get(&tx, existing_id)? {
                        return Ok(McpCreateOutcome {
                            task,
                            deduplicated: true,
                            deduplication_reason: Some("idempotency_key"),
                        });
                    }
                }
                let tasks = store::list(&tx)?;
                let in_flight = tasks.into_iter().find(|t| {
                    matches!(
                        t.status,
                        Status::Preparing
                            | Status::Running
                            | Status::Queued
                            | Status::Paused
                            | Status::Waiting(_)
                    ) && normalize_mcp_url(&t.spec.url) == normalized
                });
                (in_flight, settings.folder)
            };
            if let Some(task) = existing {
                if let Some(ref key) = clean_key {
                    shared.write(|tx| {
                        store::mcp_idempotency_record(tx, key, &url_sha256, task.id, now)
                    })?;
                }
                return Ok(McpCreateOutcome {
                    task,
                    deduplicated: true,
                    deduplication_reason: Some("in_flight_url"),
                });
            }

            let base_folder = default_folder.ok_or_else(|| {
                Error::InvalidInput("未配置默认保存目录，无法通过 MCP 创建下载".to_owned())
            })?;
            let target_folder = match folder {
                None => base_folder,
                Some(requested) => validate_mcp_target_folder(&base_folder, &requested)?,
            };
            let intake = Intake {
                url: parsed,
                headers: Vec::new(),
                post_body: None,
                folder: target_folder,
            };
            let options = AddOptions {
                suggested_filename: filename,
                start_paused: paused,
                ..AddOptions::default()
            };
            let task = shared.add_with_options(intake, options, now).await?;
            if let Some(ref key) = clean_key {
                shared.write(|tx| {
                    store::mcp_idempotency_record(tx, key, &url_sha256, task.id, now)
                })?;
            }
            Ok(McpCreateOutcome {
                task,
                deduplicated: false,
                deduplication_reason: None,
            })
        })
    }

    /// 注册网页宿主：之后要到网页里找流的任务经它开网页，`pace` 为找流的几个时长。注册时宿主算作开得了网页。
    pub fn set_page_host(&self, host: Arc<dyn crate::PageHost>, pace: crate::PagePace) {
        let _store = lock(&self.shared.store);
        self.shared.pages.set_host(host, pace);
    }

    /// 宿主此刻开不开得了网页（桌面应用：主窗口开着没有）。服务从宿主关掉网页（[`crate::PageEvent::Closed`]）或没开网页
    /// （[`crate::PageHost::open`] 为 None）得知它开不了、不再让任务去开；又开得了时由宿主的一方在这里说一声，排着的随即
    /// 依次放行。
    pub fn set_page_host_ready(&self, ready: bool) {
        let _store = lock(&self.shared.store);
        self.shared.pages.set_ready(ready);
    }

    /// 定下的网页视频任务 `id` 以网站要登录失败（[`crate::FailureKind::WebLogin`]）之后，到网页里登录：经网页的名额
    /// 开一个网页、打开任务的网址，显示给用户。任务的状态仍是失败；排着名额、网页开着由 [`Event::Stage`] 报出
    /// （[`Offer::Page`] 的 [`crate::PageAsk::Login`]），这期间继续、改请求头等报 [`Error::Running`]。用户登录好了
    /// （[`Answer::LoggedIn`]）时读网页引擎里发往任务网址的 Cookie、并进任务的请求头（同名的换成新的），关掉网页，
    /// 任务随即继续（同 [`Handle::resume`]）；不登录了（[`Answer::SkipLogin`]）、[`Handle::pause`] 或宿主关掉了网页时
    /// 关掉网页，任务照旧是失败。
    ///
    /// 不是这样的任务、没有注册网页宿主时报 [`Error::InvalidInput`]；别的拒绝的情形同 [`Handle::resume`]。
    pub fn open_page(&self, id: TaskId) -> Result<(), Error> {
        let _entered = self.runtime().enter();
        self.shared.open_login(id)
    }

    /// 任务 `id` 此刻能做的操作，最该先做的排第一（见 [`crate::plan`]）；正在放弃时没有。没有这个任务时报
    /// [`Error::NotFound`]。
    pub fn actions(&self, id: TaskId) -> Result<crate::Plan, Error> {
        let mut store = lock(&self.shared.store);
        let task = self.shared.task_in(&mut store, id)?;
        Ok(self.shared.plan(&task))
    }

    /// 全部任务，按新建先后；停下了而状态还没补写进存储的，按停下时的状态。
    pub fn tasks(&self) -> Result<Vec<Task>, Error> {
        self.shared.tasks_in(&mut lock(&self.shared.store))
    }

    /// 全部任务此刻的样子，按新建先后，与订阅方 `events` 还没取走的事件里排在这一刻之前的个数：先处理完这么多个
    /// 事件再用它，之后的事件都接在它后面。
    pub fn snapshot(&self, events: &Events) -> Result<(Vec<Snapshot>, usize), Error> {
        // 任务的增删改与准备的进展都在 `store` 锁内发事件
        let mut store = lock(&self.shared.store);
        let snapshots = self
            .shared
            .tasks_in(&mut store)?
            .into_iter()
            .map(|task| Snapshot {
                stage: self.shared.stage_of(task.id),
                plan: self.shared.plan(&task),
                unconfirmed_source: self.shared.unconfirmed_of(task.id),
                replaceable_plugin: self.shared.replaceable_plugin_of(&task),
                task,
            })
            .collect();
        Ok((snapshots, events.len()))
    }

    /// 把停下了而状态还没写进存储的补写进去。
    pub fn flush(&self) -> Result<(), Error> {
        self.shared.write(|_| Ok(()))
    }

    /// 诊断在下或做种的 BT 任务（见 [`crate::Check`]）：要一次 BT 会话的统计并查种子与 tracker 的状况。不是在下或做种
    /// 的 BT 任务时报 [`Error::InvalidInput`]（BT 会话还没建也是），统计 10 秒内没到时报 [`Error::Torrent`]。返回的
    /// 句柄在任何执行器上都可等待。
    pub fn diagnose(&self, id: TaskId) -> JoinHandle<Result<Vec<crate::Check>, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            let (spec, limit) = {
                let mut store = lock(&shared.store);
                let tx = store.transaction()?;
                let task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
                (
                    task.spec.torrent().cloned(),
                    store::settings(&tx)?.upload_limit,
                )
            };
            let not_running = || Error::InvalidInput("只有在下或做种的 BT 任务能诊断".to_owned());
            let spec = spec.ok_or_else(not_running)?;
            let seeding = if lock(&shared.running).contains_key(&id) {
                false
            } else if lock(&shared.seeders).contains_key(&id) {
                true
            } else {
                return Err(not_running());
            };
            // 在下或做种的已建过会话；关闭之后没有了
            let engine = shared.bt.existing().ok_or(Error::Closed)?;
            let cgnat_local = crate::netcheck::has_cgnat_ipv4().await;
            torrent::diagnose(
                &engine,
                &spec.info_hash,
                seeding,
                limit,
                shared.bt.proxy(),
                cgnat_local,
            )
            .await
        })
    }

    /// 查 BT 任务各文件的当前选中状态与进度（运行中/做种中直接查会话实时进度，其余从续传数据解析）。
    pub fn torrent_files(&self, id: TaskId) -> JoinHandle<Result<Vec<crate::TorrentFile>, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            let (spec, resume) = {
                let mut store = lock(&shared.store);
                let tx = store.transaction()?;
                let task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
                let spec =
                    task.spec.torrent().cloned().ok_or_else(|| {
                        Error::InvalidInput("仅 BT 任务支持查看文件列表".to_owned())
                    })?;
                let stored = store::torrent_resume(&tx, id)?;
                let resume = lock(&shared.unsaved)
                    .get(&id)
                    .and_then(|ending| ending.resume.clone())
                    .unwrap_or(stored);
                (spec, resume)
            };
            let active =
                lock(&shared.running).contains_key(&id) || lock(&shared.seeders).contains_key(&id);
            if active
                && let Some(engine) = shared.bt.existing()
                && let Ok(files) = engine.files(&spec.info_hash)
            {
                return Ok(files);
            }
            let info = tokio::task::spawn_blocking(move || TorrentInfo::of(&resume.data))
                .await
                .expect("读种子信息不会 panic，运行时关闭时本任务也一起丢弃")
                .map_err(|error| Error::Corrupt(format!("{id}的续传数据：{error}")))?;
            Ok(info.files)
        })
    }

    /// 动态修改 BT 任务的要下文件集合（至少选一个）：
    /// - 运行中：即时对活跃种子调用 `prioritize_files`（libtorrent 自动维护 `.parts` 共享边界块，已校验分片零重复拉取），并异步落盘最新续传数据；
    /// - 停着（暂停 / 排队 / 失败 / 已完成且未做种）：以暂停载入会话执行 `set_wanted_files` 导出 `.parts` 并保存续传数据；若已完成任务新增了未下完的文件，状态切回 `Paused` 供继续补下。
    pub fn set_torrent_files(
        &self,
        id: TaskId,
        wanted: Vec<i32>,
    ) -> JoinHandle<Result<Task, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            if wanted.is_empty() {
                return Err(Error::InvalidInput("至少选择一个要下载的文件".to_owned()));
            }
            let (task, spec, resume, session_state) = {
                let mut store = lock(&shared.store);
                let tx = store.transaction()?;
                let mut task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
                let spec =
                    task.spec.torrent().cloned().ok_or_else(|| {
                        Error::InvalidInput("仅 BT 任务支持修改所选文件".to_owned())
                    })?;
                let stored = store::torrent_resume(&tx, id)?;
                let unsaved = lock(&shared.unsaved).get(&id).cloned();
                if let Some(ending) = &unsaved {
                    ending.overlay(&mut task);
                }
                let resume = unsaved.and_then(|ending| ending.resume).unwrap_or(stored);
                (task, spec, resume, store::torrent_session(&tx)?)
            };
            if lock(&shared.discarding).contains(&id) {
                return Err(Error::Discarding(id));
            }
            if lock(&shared.seeders).contains_key(&id) {
                return Err(Error::Seeding(id));
            }
            let save_notify =
                lock(&shared.running)
                    .get(&id)
                    .and_then(|entry| match &entry.control {
                        Control::Torrent { save_resume, .. } => Some(save_resume.clone()),
                        _ => None,
                    });
            if let Some(save_resume) = save_notify {
                let engine = shared.bt.existing().ok_or(Error::Closed)?;
                engine.set_wanted_files(&spec.info_hash, &wanted, spec.prioritize_first_last)?;
                shared.stream.revoke_torrent_unwanted(id, &wanted);
                save_resume.notify_one();
                return Ok(task);
            }
            if !matches!(
                task.status,
                Status::Paused | Status::Queued | Status::Failed(_) | Status::Done
            ) {
                return Err(Error::InvalidInput("当前状态不支持修改所选文件".to_owned()));
            }
            let engine = shared.torrent_engine(session_state)?;
            let folder = torrent_folder(&spec);
            let updated_resume =
                torrent::update_stopped_files(engine, &spec.info_hash, &resume, &folder, &wanted)
                    .await?;
            let data = updated_resume.data.clone();
            let info = tokio::task::spawn_blocking(move || TorrentInfo::of(&data))
                .await
                .expect("读种子信息不会 panic")?;
            let has_unfinished = info.done < info.wanted();
            let updated_task = {
                let mut store = lock(&shared.store);
                // 持 store 锁重新核验并发状态，防止 update_stopped_files 期间任务已被启动、做种或放弃
                if lock(&shared.discarding).contains(&id) {
                    return Err(Error::Discarding(id));
                }
                if lock(&shared.seeders).contains_key(&id) {
                    return Err(Error::Seeding(id));
                }
                if lock(&shared.running).contains_key(&id) {
                    return Err(Error::Running(id));
                }
                shared.write_in(&mut store, |tx| {
                    let current = store::get(tx, id)?.ok_or(Error::NotFound(id))?;
                    if !matches!(
                        current.status,
                        Status::Paused | Status::Queued | Status::Failed(_) | Status::Done
                    ) {
                        return Err(Error::InvalidInput("任务状态已变更，请重试".to_owned()));
                    }
                    if current.status == Status::Done && has_unfinished {
                        store::reopen_done_torrent(tx, id, &updated_resume)
                    } else {
                        store::set_torrent_resume(tx, id, &updated_resume)?;
                        store::get(tx, id)?.ok_or(Error::NotFound(id))
                    }
                })?
            };
            shared.stream.revoke_torrent_unwanted(id, &wanted);
            shared.events.send(Event::Changed {
                task: Box::new(updated_task.clone()),
            });
            Ok(updated_task)
        })
    }

    /// 切换 BT 任务的顺序下载与首尾块优先开关（持久化到存储；任务运行中即时生效）。
    pub fn set_torrent_options(
        &self,
        id: TaskId,
        sequential: Option<bool>,
        prioritize_first_last: Option<bool>,
    ) -> Result<Task, Error> {
        let (task, spec) = {
            let mut store = lock(&self.shared.store);
            let updated = self.shared.write_in(&mut store, |tx| {
                let current = store::get(tx, id)?.ok_or(Error::NotFound(id))?;
                if current.spec.torrent().is_none() {
                    return Err(Error::InvalidInput(
                        "仅 BT 任务支持顺序下载与首尾块优先设置".to_owned(),
                    ));
                }
                store::set_torrent_options(tx, id, sequential, prioritize_first_last)
            })?;
            let spec = updated.spec.torrent().expect("已确认为 BT 任务").clone();
            (updated, spec)
        };
        let is_running = lock(&self.shared.running).contains_key(&id);
        if is_running && let Some(engine) = self.shared.bt.existing() {
            if let Some(seq) = sequential {
                engine.set_sequential(&spec.info_hash, seq)?;
            }
            if let Some(first_last) = prioritize_first_last {
                engine.set_prioritize_first_last(&spec.info_hash, first_last)?;
            }
        }
        self.shared.events.send(Event::Changed {
            task: Box::new(task.clone()),
        });
        Ok(task)
    }

    /// 为顺序 BT 视频或直链大视频签发本机 HTTP Range 边下边播地址（仅绑 `127.0.0.1` + 单任务随机令牌）。
    /// 对 BT 任务会自动开启顺序下载与首尾块优先，保证首帧快速就绪。
    pub fn stream_url(
        &self,
        id: TaskId,
        file_index: Option<i32>,
    ) -> Result<crate::StreamTarget, Error> {
        let _entered = self.runtime().enter();
        let (task, settings_proxy, resume) = {
            let mut store = lock(&self.shared.store);
            let tx = store.transaction()?;
            let mut task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
            if let Some(ending) = lock(&self.shared.unsaved).get(&id) {
                ending.overlay(&mut task);
            }
            let proxy = store::settings(&tx)?.proxy;
            let resume = if task.spec.torrent().is_some() {
                let stored = store::torrent_resume(&tx, id)?;
                Some(
                    lock(&self.shared.unsaved)
                        .get(&id)
                        .and_then(|ending| ending.resume.clone())
                        .unwrap_or(stored),
                )
            } else {
                None
            };
            (task, proxy, resume)
        };
        if lock(&self.shared.discarding).contains(&id) {
            return Err(Error::Discarding(id));
        }
        match &task.spec.kind {
            Kind::Torrent(spec) => {
                let save_dir = torrent_folder(spec);
                let active = lock(&self.shared.running).contains_key(&id)
                    || lock(&self.shared.seeders).contains_key(&id);
                if active && let Some(engine) = self.shared.bt.existing() {
                    let files = engine.files(&spec.info_hash)?;
                    let chosen = pick_stream_torrent_file(&files, file_index)?;
                    let span = engine.file_piece_span(&spec.info_hash, chosen.index)?;
                    // 先完成所有合法性校验后再持久化开启顺序下载与首尾块优先
                    if !spec.sequential || !spec.prioritize_first_last {
                        let _ = self.set_torrent_options(id, Some(true), Some(true));
                    }
                    let file_path = save_dir.join(&span.path);
                    let total_bytes = u64::try_from(span.file_size).unwrap_or(chosen.size);
                    let piece_length = u64::try_from(span.piece_length).unwrap_or(0);
                    let file_offset = u64::try_from(span.file_offset).unwrap_or(0);
                    let shared_for_done = Arc::downgrade(&self.shared);
                    let is_task_done: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
                        let Some(shared) = shared_for_done.upgrade() else {
                            return false;
                        };
                        let mut store = lock(&shared.store);
                        let Ok(tx) = store.transaction() else {
                            return false;
                        };
                        let Ok(Some(mut t)) = store::get(&tx, id) else {
                            return false;
                        };
                        if let Some(ending) = lock(&shared.unsaved).get(&id) {
                            ending.overlay(&mut t);
                        }
                        t.status == Status::Done
                    });
                    return self.shared.stream.register(
                        id,
                        Some(chosen.index),
                        &span.path,
                        crate::stream::StreamSource::Torrent {
                            bt: self.shared.bt.clone(),
                            info_hash: spec.info_hash.clone(),
                            file_index: chosen.index,
                            file_path,
                            total_bytes,
                            piece_length,
                            file_offset,
                            is_task_done,
                        },
                    );
                }
                // 非运行中：仅在任务已 Done 或该文件已校验字节达到完整大小且磁盘存在时提供只读 Range 流（绝不把稀疏占位文件当成品）
                let resume = resume.ok_or_else(|| Error::NotFound(id))?;
                let info = TorrentInfo::of(&resume.data)?;
                let chosen = pick_stream_torrent_file(&info.files, file_index)?;
                let file_path = save_dir.join(&chosen.path);
                let verified_complete = task.status == Status::Done || chosen.done >= chosen.size;
                let ready = verified_complete
                    && std::fs::symlink_metadata(&file_path)
                        .ok()
                        .is_some_and(|m| m.file_type().is_file() && m.len() >= chosen.size);
                if !ready {
                    return Err(Error::InvalidInput(
                        "请先开始下载该 BT 任务后再使用边下边播".to_owned(),
                    ));
                }
                self.shared.stream.register(
                    id,
                    Some(chosen.index),
                    &chosen.path,
                    crate::stream::StreamSource::DirectFile {
                        final_path: file_path,
                        work_dir: save_dir,
                        url: task.spec.url.clone(),
                        headers: Vec::new(),
                        proxy: Proxy::Direct,
                        total_bytes: chosen.size,
                        accepts_ranges: false,
                        if_range: None,
                    },
                )
            }
            Kind::File(file) => {
                let work_dir = task
                    .work_dir
                    .clone()
                    .unwrap_or_else(|| naming::file_work_dir(&file.path));
                let local_state = crate::file::read_local_file_state(&work_dir).ok();
                let disk_len = std::fs::symlink_metadata(&file.path)
                    .ok()
                    .filter(|m| m.file_type().is_file())
                    .map(|m| m.len());
                let total_bytes = file
                    .expected
                    .length
                    .or_else(|| local_state.as_ref().and_then(|s| s.recorded_length))
                    .or(disk_len)
                    .ok_or_else(|| {
                        Error::InvalidInput("文件总大小未知，暂不支持边下边播".to_owned())
                    })?;
                if total_bytes == 0 {
                    return Err(Error::InvalidInput("空文件无法边下边播".to_owned()));
                }
                let filename = file
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("video.mp4");
                let proxy = task.proxy.0.clone().unwrap_or(settings_proxy);
                let headers = self
                    .shared
                    .effective_headers(id, &task.spec.url, &task.spec.headers);
                let if_range = crate::stream::select_if_range(
                    local_state
                        .as_ref()
                        .and_then(|s| s.recorded_etag.as_deref())
                        .or(file.expected.etag.as_deref()),
                    local_state
                        .as_ref()
                        .and_then(|s| s.recorded_last_modified.as_deref())
                        .or(file.expected.last_modified.as_deref()),
                );
                self.shared.stream.register(
                    id,
                    None,
                    filename,
                    crate::stream::StreamSource::DirectFile {
                        final_path: file.path.clone(),
                        work_dir,
                        url: task.spec.url.clone(),
                        headers,
                        proxy,
                        total_bytes,
                        accepts_ranges: file.expected.accepts_ranges,
                        if_range,
                    },
                )
            }
            Kind::Hls(hls) => {
                let (final_file, final_hls_dir) = match &hls.output {
                    OutputSpec::Mp4(p) | OutputSpec::Matroska(p) => (Some(p.clone()), None),
                    OutputSpec::Hls(dir) => (None, Some(dir.clone())),
                    OutputSpec::Both { mp4, hls } => (Some(mp4.clone()), Some(hls.clone())),
                };
                // 已完成且成品单文件存在：直接走标准 HTTP Range 流，秒开且全片任意拖动
                if task.status == Status::Done
                    && let Some(path) = &final_file
                    && let Ok(meta) = std::fs::symlink_metadata(path)
                    && meta.file_type().is_file()
                    && meta.len() > 0
                {
                    let filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("video.mp4");
                    let work_dir = task
                        .work_dir
                        .clone()
                        .unwrap_or_else(|| path.parent().unwrap_or(path).to_path_buf());
                    return self.shared.stream.register(
                        id,
                        None,
                        filename,
                        crate::stream::StreamSource::DirectFile {
                            final_path: path.clone(),
                            work_dir,
                            url: task.spec.url.clone(),
                            headers: Vec::new(),
                            proxy: Proxy::Direct,
                            total_bytes: meta.len(),
                            accepts_ranges: false,
                            if_range: None,
                        },
                    );
                }
                let work_dir = match &task.work_dir {
                    Some(wd) => wd.clone(),
                    None => match &final_hls_dir {
                        Some(dir) => dir.clone(),
                        None => {
                            return Err(Error::InvalidInput(
                                "HLS 任务尚未开始下载，暂无法边下边播".to_owned(),
                            ));
                        }
                    },
                };
                if !matches!(task.status, Status::Running | Status::Done) && !work_dir.exists() {
                    return Err(Error::InvalidInput(
                        "HLS 任务尚未写入分片，请稍后再试".to_owned(),
                    ));
                }
                let shared_for_done = Arc::downgrade(&self.shared);
                let is_task_done: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
                    let Some(shared) = shared_for_done.upgrade() else {
                        return false;
                    };
                    let mut store = lock(&shared.store);
                    let Ok(tx) = store.transaction() else {
                        return false;
                    };
                    let Ok(Some(mut t)) = store::get(&tx, id) else {
                        return false;
                    };
                    if let Some(ending) = lock(&shared.unsaved).get(&id) {
                        ending.overlay(&mut t);
                    }
                    t.status == Status::Done
                });
                let shared_for_ctl = Arc::downgrade(&self.shared);
                let vod_control: Arc<dyn Fn() -> Option<JobControl> + Send + Sync> =
                    Arc::new(move || {
                        let shared = shared_for_ctl.upgrade()?;
                        let running = lock(&shared.running);
                        match &running.get(&id)?.control {
                            Control::Hls(ctl) => Some(ctl.clone()),
                            Control::HlsLive { active, .. } => lock(active).clone(),
                            _ => None,
                        }
                    });
                self.shared.stream.register(
                    id,
                    None,
                    "index.m3u8",
                    crate::stream::StreamSource::Hls(crate::stream_hls::HlsStreamSource {
                        work_dir,
                        final_hls_dir,
                        is_task_done,
                        vod_control,
                        live: hls.live,
                        state: Arc::new(Mutex::new(crate::stream_hls::HlsStreamState::default())),
                    }),
                )
            }
            Kind::Web(web) => {
                if task.status != Status::Done {
                    return Err(Error::InvalidInput(
                        "网页视频任务下载完成后可使用内置播放器播放".to_owned(),
                    ));
                }
                let meta = std::fs::symlink_metadata(&web.path)
                    .map_err(|_| Error::InvalidInput("成品文件不存在，无法播放".to_owned()))?;
                if !meta.file_type().is_file() || meta.len() == 0 {
                    return Err(Error::InvalidInput("成品文件为空或不可读".to_owned()));
                }
                let filename = web
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("video.mp4");
                let work_dir = web.path.parent().map(Path::to_path_buf).unwrap_or_default();
                self.shared.stream.register(
                    id,
                    None,
                    filename,
                    crate::stream::StreamSource::DirectFile {
                        final_path: web.path.clone(),
                        work_dir,
                        url: task.spec.url.clone(),
                        headers: Vec::new(),
                        proxy: Proxy::Direct,
                        total_bytes: meta.len(),
                        accepts_ranges: false,
                        if_range: None,
                    },
                )
            }
            _ => Err(Error::InvalidInput(
                "仅 HLS、BT、直链文件与已完成网页视频支持本地播放流".to_owned(),
            )),
        }
    }

    /// 检查指定任务（及 BT 文件序号）的本地边下边播流令牌是否仍然有效。
    /// 任务被移除、放弃或 BT 对应文件被取消勾选后立即返回 `false`。
    pub fn is_stream_active(&self, id: TaskId, file_index: Option<i32>) -> bool {
        self.shared.stream.is_active(id, file_index)
    }

    /// 手动刷新正在下载或做种的 BT 任务的节点（严格遵守 tracker `min_interval`，私有种子不触达 DHT / LSD）。
    pub fn reannounce_torrent(&self, id: TaskId) -> Result<(), Error> {
        let spec = {
            let mut store = lock(&self.shared.store);
            let tx = store.transaction()?;
            let task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
            task.spec.torrent().cloned()
        };
        let not_running = || Error::InvalidInput("只有在下或做种的 BT 任务能刷新节点".to_owned());
        let spec = spec.ok_or_else(not_running)?;
        let active = lock(&self.shared.running).contains_key(&id)
            || lock(&self.shared.seeders).contains_key(&id);
        if !active {
            return Err(not_running());
        }
        let engine = self.shared.bt.existing().ok_or(Error::Closed)?;
        engine.reannounce(&spec.info_hash)
    }

    /// 运行中 BT 会话当前实际监听的端口与最近监听错误（未启动 BT 会话时为 None）。
    pub fn bt_listen_status(&self) -> (Option<u16>, Option<String>) {
        match self.shared.bt.existing() {
            Some(engine) => (engine.listen_port(), engine.listen_error()),
            None => (None, None),
        }
    }

    /// 检测 BT 用的网络（见 [`crate::NetworkReport`]）：并行探直连与 IPv6 的 DHT、UDP 的 tracker（公共 tracker 列表
    /// 取到了时）、经 BT 代理的 DHT（设了时；探到的结果同时记进 BT 引擎），再读 BT 会话报的监听、端口映射与连入（还没
    /// 建会话时不建，这几项不测）。设了 BT 代理时也从本机直连测一次。约 10 秒，最多 25 秒，过了报
    /// [`Error::TimedOut`]；开不了 UDP 套接字时报 [`Error::Io`]。返回的句柄在任何执行器上都可等待，释放它即取消。
    pub fn check_network(&self) -> AbortOnDropHandle<Result<crate::NetworkReport, Error>> {
        let shared = self.shared.clone();
        AbortOnDropHandle::new(self.runtime().spawn(async move {
            tokio::time::timeout(NETWORK_CHECK_TIMEOUT, shared.check_network())
                .await
                .map_err(|_| Error::TimedOut {
                    action: crate::TimeoutAction::Network,
                    after: NETWORK_CHECK_TIMEOUT,
                })?
        }))
    }

    /// 让下完的 BT 任务做种（照做种的设置，到了停的条件即停）：记下在做种，加入 BT 会话、校验已下的文件后只上传；文件
    /// 不全时停下（[`SeedEnd::Incomplete`]），不补下。开始与停下照常以 [`Event::SeedingStarted`] 与
    /// [`Event::SeedingEnded`] 报来。不是下完的 BT 任务时报 [`Error::InvalidInput`]，已在做种时报 [`Error::Seeding`]，
    /// 正在退出时报 [`Error::Closed`]。
    pub fn seed(&self, id: TaskId) -> Result<(), Error> {
        let _entered = self.runtime().enter();
        self.shared.start_seeding(id)
    }

    /// 停止做种：随即记为不再做种（之后应用退出或崩溃也不再接着做），再存下进度、从 BT 会话里移除；停下后发
    /// [`Event::SeedingEnded`]。没在做种时什么也不做；记不进存储时报错，做种照旧。
    pub fn stop_seeding(&self, id: TaskId) -> Result<(), Error> {
        self.shared.stop_seeding(id).map(drop)
    }

    /// 认出 `host:port` 上的代理（见 [`crate::ProxyProtocol`]），返回存进设置的地址；不存。返回的句柄在任何执行器上都
    /// 可等待，释放它即取消。最多十几秒（HTTP 代理要先连上外面的地址才回）。
    pub fn identify_proxy(
        &self,
        host: String,
        port: u16,
        login: Option<crate::ProxyLogin>,
        wanted: crate::ProxyWanted,
    ) -> AbortOnDropHandle<Result<Url, crate::ProxyProbeError>> {
        AbortOnDropHandle::new(self.runtime().spawn(async move {
            crate::proxy_probe::identify(&host, port, login.as_ref(), wanted).await
        }))
    }

    /// 查 `feed` 上有没有比本应用新的版本，经设置里的代理；没有时为 None。返回的句柄在任何执行器上都可等待，释放它即
    /// 取消。查不到等见 [`Error::UpdateCheck`] 和 [`Error::Update`]；读不出设置时直接报错。
    pub fn check_update(
        &self,
        feed: &UpdateFeed,
    ) -> Result<AbortOnDropHandle<Result<Option<Release>, Error>>, Error> {
        let proxy = self.settings()?.proxy;
        let (engine, feed) = (self.shared.engine.clone(), feed.clone());
        Ok(AbortOnDropHandle::new(self.runtime().spawn(async move {
            update::check(&engine, &feed, &proxy, Version::current()).await
        })))
    }

    /// 携带可选 `ETag` (`If-None-Match`) 执行条件检查：优先查官网 `release.json`（304 零正文），失败自动回退 GitHub API。
    pub fn check_update_conditional(
        &self,
        feed: &UpdateFeed,
        etag: Option<String>,
    ) -> Result<AbortOnDropHandle<Result<crate::UpdateCheckOutcome, Error>>, Error> {
        let proxy = self.settings()?.proxy;
        let (engine, feed) = (self.shared.engine.clone(), feed.clone());
        Ok(AbortOnDropHandle::new(self.runtime().spawn(async move {
            update::check_conditional(&engine, &feed, &proxy, Version::current(), etag.as_deref())
                .await
        })))
    }

    /// 订阅官网匿名只读休眠 WebSocket 实时更新广播；`feed.live_ws` 未配置时返回 `Ok(None)`。
    /// 释放返回的 [`crate::UpdateSubscription`] 即主动断连并停止后台任务。
    pub fn subscribe_updates(
        &self,
        feed: &UpdateFeed,
    ) -> Result<Option<crate::UpdateSubscription>, Error> {
        let proxy = self.settings()?.proxy;
        Ok(crate::update_live::spawn(
            self.runtime(),
            feed.clone(),
            proxy,
            Version::current(),
        ))
    }

    /// 下载 `release` 里本平台的安装包（经设置里的代理，放在 `feed.dir`，没下完的再下时接着下），优先尝试官网边缘镜像，
    /// 镜像不可用或验签失败时清理临时文件并自动回退 GitHub Releases 官方直链。无论来源，落盘后强制用内置公钥校验
    /// `minisign` 签名与可信注释，任何篡改硬性拒绝并删掉临时文件。
    pub fn download_update(
        &self,
        feed: &UpdateFeed,
        release: &Release,
    ) -> Result<UpdateDownload, Error> {
        if let Some(managed) = &feed.managed_by {
            return Err(Error::Update(managed.hint()));
        }
        let package = release.package.clone().ok_or_else(|| {
            Error::Update("此平台不支持自动更新，请到下载页下载新版本".to_owned())
        })?;
        let proxy = self.settings()?.proxy;
        let (engine, key, dir, release) = (
            self.shared.engine.clone(),
            feed.public_key.clone(),
            feed.dir.clone(),
            release.clone(),
        );
        let (progress, received) = watch::channel(0);
        let handle = self.runtime().spawn(async move {
            // 每个候选源独立绑定其对应的 (安装包 URL, .minisig URL, 签名拉取超时)：
            // 边缘镜像若下载中断、签名损坏或验签不符，清理其工作目录并彻底切换到 GitHub 官方安装包 + 官方 .minisig，
            // 杜绝被篡改的镜像 .minisig 毒化官方直链回退。
            let mut candidates: Vec<(Url, Url, Option<Duration>)> = Vec::with_capacity(2);
            if let Some(mirror) = package.mirror_url.clone() {
                let mirror_sig = package
                    .mirror_signature
                    .clone()
                    .unwrap_or_else(|| package.signature.clone());
                candidates.push((mirror, mirror_sig, Some(update::mirror_signature_timeout())));
            }
            candidates.push((package.url.clone(), package.signature.clone(), None));

            let mut last_error = None;
            for (idx, (candidate_url, candidate_sig_url, sig_timeout)) in
                candidates.iter().enumerate()
            {
                if idx > 0 {
                    progress.send_replace(0);
                    remove_partial_update_files(&dir, &package.name);
                }
                let (pub_key, signature) = match update::signature_from(
                    &engine,
                    &proxy,
                    &key,
                    release.version,
                    &package.name,
                    candidate_sig_url,
                    *sig_timeout,
                )
                .await
                {
                    Ok(pair) => pair,
                    Err(error) => {
                        last_error = Some(error);
                        continue;
                    }
                };
                let transfer = UpdateTransfer {
                    engine: &engine,
                    proxy: &proxy,
                    url: candidate_url,
                    dir: &dir,
                    name: &package.name,
                    key: &pub_key,
                    signature: &signature,
                    progress: &progress,
                };
                match download_and_verify_update(transfer).await {
                    Ok(path) => {
                        return Ok(Downloaded {
                            version: release.version,
                            path,
                            dir,
                        });
                    }
                    Err(error) => {
                        remove_partial_update_files(&dir, &package.name);
                        last_error = Some(error);
                    }
                }
            }
            Err(last_error.unwrap_or_else(|| {
                Error::Update(format!("下载不了 {}：没有可用的下载地址", package.name))
            }))
        });
        Ok(UpdateDownload {
            received,
            done: AbortOnDropHandle::new(handle),
        })
    }

    /// 装上验过签名的安装包，返回退出之后怎么接着做（见 [`crate::Restart`]：退出已不可撤回时起它）。没装上时报
    /// [`Error::Update`]（已装的版本不受影响，可再试），换到一半时报 [`Error::UpdateStranded`]。返回的句柄在任何执行器
    /// 上都可等待。
    pub fn install_update(&self, downloaded: Downloaded) -> JoinHandle<Result<Restart, Error>> {
        self.runtime()
            .spawn_blocking(move || update::install(&downloaded.path, &downloaded.dir))
    }

    /// 内置 PikPak 已迁出为独立云离线插件，此兼容入口不再直接发起内置登录。
    pub fn login_pikpak(&self) -> AbortOnDropHandle<Result<PikPakLogin, Error>> {
        AbortOnDropHandle::new(self.runtime().spawn(async move {
            Err(Error::InvalidInput(
                "内置 PikPak 已迁出为独立云离线插件，请在插件市场安装并登录对应云离线插件"
                    .to_owned(),
            ))
        }))
    }

    /// 兼容入口：彻底清除旧 `cloud_account` 表中历史遗留的 PikPak 凭据。
    pub fn logout_pikpak(&self) -> Result<(), Error> {
        self.clear_legacy_pikpak_credentials().map(|_| ())
    }

    /// 云离线任务的文件与各自下完没有（列出文件之前为空），任务不在运行时显示已下多少；没有这个任务时报
    /// [`Error::NotFound`]。
    pub fn cloud_files(&self, id: TaskId) -> Result<Vec<crate::CloudFile>, Error> {
        let mut store = lock(&self.shared.store);
        let tx = store.transaction()?;
        store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
        store::cloud_files(&tx, id)
    }

    /// 内置 PikPak 已迁出为独立云离线插件：绝不自动读取旧 `cloud_account` 凭据，始终返回 `None`。
    pub fn pikpak_user(&self) -> Result<Option<String>, Error> {
        Ok(None)
    }

    /// BT 任务存着的续传数据里的种子信息：任务不在运行时显示要下多少、已下多少。没有这个 BT 任务时报
    /// [`Error::NotFound`]；返回的句柄在任何执行器上都可等待。
    pub fn inspect_torrent(&self, id: TaskId) -> JoinHandle<Result<SavedTorrent, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            let resume = {
                let mut store = lock(&shared.store);
                let tx = store.transaction()?;
                let stored = store::torrent_resume(&tx, id)?;
                // 停下时要到的还没写进存储的（待补写）比存储里的新
                lock(&shared.unsaved)
                    .get(&id)
                    .and_then(|ending| ending.resume.clone())
                    .unwrap_or(stored)
            };
            // 读种子信息要解析整个续传数据（大种子有几 MB），在阻塞线程上做；存储里的读不出即被改动过
            let info = tokio::task::spawn_blocking(move || TorrentInfo::of(&resume.data))
                .await
                .expect("读种子信息不会 panic，运行时关闭时本任务也一起丢弃")
                .map_err(|error| Error::Corrupt(format!("{id}的续传数据：{error}")))?;
            Ok(SavedTorrent {
                info,
                trusted: resume.trusted,
            })
        })
    }

    /// 继续暂停或失败的任务：照新建时的请求再开始，任务目录里已完成的不重下（文件任务在服务器不支持范围请求或没给出
    /// 大小时从头下）；之前选了只写出已录的，从此改回续录
    /// （[`Task::write_only`] 为否）。在运行、正在放弃、已完成、放弃没做完的报 [`Error::Running`]、[`Error::Discarding`]、
    /// [`Error::AlreadyDone`]、[`Error::DiscardUnfinished`]，没有自己的任务目录的报 [`Error::NoWorkDir`]。返回开始后的
    /// 任务（运行中）。存储写不进时任务已开始，随即取消，停下后照常发 [`Event::Ended`]。
    pub fn resume(&self, id: TaskId) -> Result<Task, Error> {
        let _entered = self.runtime().enter();
        self.shared.resume(id, Run::Resume, false)
    }

    /// 绕过「同时下载数」并发上限立即开始排队中的任务：仅接受排队中（`Status::Queued`）的任务；
    /// 若此刻名额未满则按正常占名额启动，仅在名额已满时绕过上限。
    pub fn start_now(&self, id: TaskId) -> Result<Task, Error> {
        let _entered = self.runtime().enter();
        self.shared.resume(id, Run::Resume, true)
    }

    /// 将指定任务（可多选）移到队列最前，保持传入列表的相对顺序。
    pub fn move_to_front(&self, ids: &[TaskId]) -> Result<(), Error> {
        let _entered = self.runtime().enter();
        let changed = {
            let mut store = lock(&self.shared.store);
            let changed = self
                .shared
                .write_in(&mut store, |tx| store::move_to_front(tx, ids))?;
            for task in &changed {
                self.shared.events.send(Event::Changed {
                    task: Box::new(task.clone()),
                });
            }
            changed
        };
        if !changed.is_empty() {
            self.shared.drain_queue();
        }
        Ok(())
    }

    /// 将任务 `id` 移动到队列中任务 `before` 之前（`None` 表示排到末尾）。
    pub fn move_in_queue(&self, id: TaskId, before: Option<TaskId>) -> Result<(), Error> {
        let _entered = self.runtime().enter();
        let changed = {
            let mut store = lock(&self.shared.store);
            let changed = self
                .shared
                .write_in(&mut store, |tx| store::move_in_queue(tx, id, before))?;
            for task in &changed {
                self.shared.events.send(Event::Changed {
                    task: Box::new(task.clone()),
                });
            }
            changed
        };
        if !changed.is_empty() {
            self.shared.drain_queue();
        }
        Ok(())
    }

    /// 设置单任务下载限速（字节每秒；None 为不限），运行中即时生效。直播任务不支持单任务限速，返回 [`Error::InvalidInput`]。
    pub fn set_task_speed_limit(
        &self,
        id: TaskId,
        limit: Option<NonZeroU64>,
    ) -> Result<Task, Error> {
        let _entered = self.runtime().enter();
        let task = {
            let mut store = lock(&self.shared.store);
            let task = self.shared.write_in(&mut store, |tx| {
                let mut task = store::get(tx, id)?.ok_or(Error::NotFound(id))?;
                if task.spec.is_live() {
                    return Err(Error::InvalidInput("直播录制不支持单任务限速".to_owned()));
                }
                store::set_task_speed_limit(tx, id, limit)?;
                task.speed_limit = limit;
                Ok(task)
            })?;
            if let Some(running) = lock(&self.shared.running).get(&id) {
                running.control.set_speed_limit(limit);
            }
            self.shared.events.send(Event::Changed {
                task: Box::new(task.clone()),
            });
            task
        };
        if let Some((plugin_id, snapshot)) =
            self.shared.speed.update_multiplex_task_limit(id, limit)
            && let Some(runner) = self.shared.plugins.runner(&plugin_id)
        {
            self.runtime().spawn(async move {
                runner.update_control(None, None, Some(&snapshot)).await;
            });
        }
        Ok(task)
    }

    /// 定下的网页视频任务 `id` 因插件未装或已损坏而失败之后，先安装或重装它所需的插件，装好即照新建时的请求继续下
    /// （同 [`Handle::resume`]）。不是网页视频任务时报 [`Error::InvalidInput`]，此平台不支持插件时报
    /// [`Error::PluginUnavailable`]；其余拒绝的情形同 [`Handle::resume`]。
    pub fn install_task_plugin(&self, id: TaskId) -> Result<Task, Error> {
        let _entered = self.runtime().enter();
        self.shared.resume(id, Run::InstallPlugin, false)
    }

    /// 不再续录，只把停着的直播录制任务目录里已录的写成输出（见 [`Engine::merge_recorded`]）：用于来源变了、接不上，
    /// 或不想再录的时候。记下这个选择（[`Task::write_only`]），之后由 [`Handle::resume`] 改回续录。拒绝的情形同
    /// [`Handle::resume`]；目录里是点播的下载、或没有录到可合并的分片时，任务以失败
    /// （[`crate::FailureKind::NothingToWrite`]）停下。返回开始后的任务，停下后照常发 [`Event::Ended`]。
    pub fn write_recorded(&self, id: TaskId) -> Result<Task, Error> {
        let _entered = self.runtime().enter();
        self.shared.resume(id, Run::WriteRecorded, false)
    }

    /// 把停着的任务的输出改为只要本地 HLS，任务目录不变，已下的分片照样用：用于内容放不进 MP4
    /// （[`crate::FailureKind::Mp4Unsupported`]）之后，再继续或只写出已录的。只要 MP4 的，目录与 MP4 同名、去掉扩展名；
    /// 两者都要的留下原来的本地 HLS；只要本地 HLS 的不变。返回改后的任务。新路径已被别的任务占着时报
    /// [`Error::PathTaken`]；拒绝的情形同 [`Handle::set_headers`]。
    pub fn switch_to_hls(&self, id: TaskId) -> Result<Task, Error> {
        self.shared.change(|tx| {
            let mut task = self.shared.stopped(tx, id)?;
            let Kind::Hls(spec) = &mut task.spec.kind else {
                return Err(Error::NotHls(id));
            };
            if spec.audio_only {
                return Err(Error::InvalidInput(
                    "仅音频任务不能切换为本地 HLS".to_owned(),
                ));
            }
            let hls = match &spec.output {
                OutputSpec::Hls(_) => return Ok(task),
                OutputSpec::Mp4(path) | OutputSpec::Matroska(path) => path.with_extension(""),
                OutputSpec::Both { hls, .. } => hls.clone(),
            };
            spec.output = OutputSpec::Hls(hls);
            store::set_output(tx, id, &spec.output)?;
            clear_mp4_failure(tx, task)
        })
    }

    /// 把停着的任务（HLS / DASH 或网页视频）的输出容器无损改存为 MKV（`.mkv` / 仅音频 `.mka`），任务目录与已验证的
    /// 分片/分轨文件保持不动，继续或写出已录内容时零网络重下：用于所选编码或字幕无法装入 MP4
    /// （[`crate::FailureKind::Mp4Unsupported`]）之后再继续。已是 MKV 的幂等返回；纯本地 HLS 或原样直存的单路网页任务
    /// 报 [`Error::InvalidInput`]。新路径已被别的任务占着时报 [`Error::PathTaken`]。
    pub fn switch_to_matroska(&self, id: TaskId) -> Result<Task, Error> {
        self.shared.change(|tx| {
            let mut task = self.shared.stopped(tx, id)?;
            match &mut task.spec.kind {
                Kind::Web(spec) => {
                    match spec.container {
                        crate::web::Container::Matroska => return Ok(task),
                        crate::web::Container::Original => {
                            return Err(Error::InvalidInput(format!("{id}保持原样，不转封装")));
                        }
                        crate::web::Container::Mp4 => {}
                    }
                    spec.container = crate::web::Container::Matroska;
                    let ext = if spec.video.is_none() { "mka" } else { "mkv" };
                    spec.path = spec.path.with_extension(ext);
                    task.spec.title = store::set_web_output(tx, id, spec.container, &spec.path)?;
                    clear_mp4_failure(tx, task)
                }
                Kind::Hls(spec) => {
                    let ext = if spec.audio_only { "mka" } else { "mkv" };
                    let mkv = match &spec.output {
                        OutputSpec::Matroska(_) => return Ok(task),
                        OutputSpec::Hls(_) => {
                            return Err(Error::InvalidInput(format!(
                                "{id}仅保存本地 HLS，不转封装"
                            )));
                        }
                        OutputSpec::Mp4(path) | OutputSpec::Both { mp4: path, .. } => {
                            path.with_extension(ext)
                        }
                    };
                    spec.output = OutputSpec::Matroska(mkv);
                    store::set_output(tx, id, &spec.output)?;
                    clear_mp4_failure(tx, task)
                }
                _ => Err(Error::InvalidInput(format!("{id}不支持改存为 MKV"))),
            }
        })
    }

    /// 把停着的网页视频任务的输出容器从 MP4 改为 MKV（兼容旧入口，仅接受网页视频任务）。
    pub fn switch_web_to_matroska(&self, id: TaskId) -> Result<Task, Error> {
        let task = self.shared.task(id)?;
        if task.spec.web().is_none() {
            return Err(Error::InvalidInput(format!("{id}不是网页视频任务")));
        }
        self.switch_to_matroska(id)
    }

    /// 存储里的任务 `id`，停下了而状态还没补写进存储的按停下时的状态；没有时报 [`Error::NotFound`]。
    pub fn task(&self, id: TaskId) -> Result<Task, Error> {
        self.shared.task(id)
    }

    /// 任务目录里已完成的内容（见 [`Engine::inspect`]）：任务不在运行时显示已下了多少、继续前算出续传的起点。任务没有
    /// 自己的任务目录时为 None；10 秒内读不完报 [`Error::TimedOut`]。返回的句柄在任何执行器上都
    /// 可等待。
    pub fn inspect(&self, id: TaskId) -> JoinHandle<Result<Option<Saved>, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            let Some(work_dir) = shared.get(id)?.work_dir else {
                return Ok(None);
            };
            tokio::time::timeout(INSPECT_TIMEOUT, shared.engine.inspect(&work_dir))
                .await
                .map_err(|_| Error::TimedOut {
                    action: crate::TimeoutAction::Inspect(id),
                    after: INSPECT_TIMEOUT,
                })?
                .map_err(Error::from)
        })
    }

    /// 停着的网页视频任务在任务目录里已下的字节（见 `web_task::saved_web`）：不在运行时显示已下了多少。不是网页视频任务
    /// 时报 [`Error::InvalidInput`]；10 秒内读不完报 [`Error::TimedOut`]。返回的句柄在任何执行器上都可等待。
    pub fn inspect_web(&self, id: TaskId) -> JoinHandle<Result<u64, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            let task = shared.get(id)?;
            let (Some(spec), Some(work_dir)) = (task.spec.web(), task.work_dir.as_deref()) else {
                return Err(Error::InvalidInput(format!("{id}不是网页视频任务")));
            };
            let verified_dir = shared.plugins.home().verified_task_dir(&spec.plugin, id.0);
            let staging_dir = shared
                .plugins
                .runner(&spec.plugin)
                .map(|r| r.slot_staging_task_dir(task.plugin_account.as_deref(), id.0));
            tokio::time::timeout(
                INSPECT_TIMEOUT,
                web_task::saved_web(
                    &shared.engine,
                    spec,
                    work_dir,
                    &verified_dir,
                    staging_dir.as_deref(),
                    task.web_saved_bytes,
                ),
            )
            .await
            .map_err(|_| Error::TimedOut {
                action: crate::TimeoutAction::Inspect(id),
                after: INSPECT_TIMEOUT,
            })?
        })
    }

    /// 从存储里删掉任务，输出不动：用于已完成的（任务目录已在完成时删掉，输出归用户；BT 另删保存目录里它的 `.parts`
    /// 文件，删不掉时发 [`Event::Orphaned`]）与没有自己的任务目录的 HLS、文件任务。别的报 [`Error::NotFinished`]：它们
    /// 的任务目录（BT 为下了的文件）要用 [`Handle::discard`] 一起删，还没定下的任务也只经它删；在运行的报 [`Error::Running`]。在做种的先停止做种（同 [`Handle::stop_seeding`]，
    /// 记不进存储时报那个错，做种照旧），停下后再删；等的期间又开始做种时报 [`Error::Seeding`]。返回的句柄在任何执行器
    /// 上都可等待。
    pub fn forget(&self, id: TaskId) -> JoinHandle<Result<(), Error>> {
        self.shared.stream.revoke_task(id);
        let shared = self.shared.clone();
        let stopping = shared.stop_seeding(id);
        let _entered = self.runtime().enter();
        self.shared.tracker.spawn(async move {
            if let Some(mut ended) = stopping? {
                // 发送端随做种的任务结束而释放：那时已停下
                let _ended = ended.wait_for(|ended| *ended).await;
            }
            shared.forget(id)
        })
    }

    /// 连同已完成的受管输出文件（主输出、关联外挂 `.srt` 字幕、本地 HLS 目录或 BT/云离线受管文件）一起删除任务记录。
    /// 仅允许对 [`Status::Done`] 任务调用；若正在做种会先停止做种。删除路径采用幂等与安全边界检查（绝不跟随符号链接删外部目录），
    /// 任一文件因被占用等原因删不掉时返回错误并保留任务记录，可安全重试。
    pub fn delete_with_files(&self, id: TaskId) -> JoinHandle<Result<(), Error>> {
        self.shared.stream.revoke_task(id);
        let shared = self.shared.clone();
        let _entered = self.runtime().enter();
        self.shared.tracker.spawn(async move {
            {
                let _store = lock(&shared.store);
                if lock(&shared.appending_subtitles).contains(&id) {
                    return Err(Error::Running(id));
                }
                let mut discarding = lock(&shared.discarding);
                if !discarding.insert(id) {
                    return Err(Error::Discarding(id));
                }
            }
            let _guard = DiscardGuard {
                id,
                shared: shared.clone(),
            };
            if let Some(mut ended) = shared.stop_seeding(id)? {
                let _ended = ended.wait_for(|ended| *ended).await;
            }
            let plan = shared.collect_done_file_targets(id)?;
            delete_done_file_targets(&shared, id, plan).await?;
            shared.forget_inner(id, true)
        })
    }

    /// 仅修改当前任务，None 恢复跟随全局。提交前检查任务仍处于可改状态。
    pub fn set_task_proxy(&self, id: TaskId, proxy: Option<Proxy>) -> Result<Task, Error> {
        if let Some(value) = &proxy {
            Setting::Proxy(value.clone()).check()?;
        }
        let mut store = lock(&self.shared.store);
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let tx = store.transaction()?;
        let applied = self.shared.apply_unsaved(&tx)?;
        let mut task = self.shared.stopped(&tx, id)?;
        if !task.can_set_proxy() {
            return Err(Error::InvalidInput(format!("{id}当前无法单独设置代理")));
        }
        if proxy.is_some() && self.task_uses_multiplex_plugin(&task) {
            return Err(Error::InvalidInput(
                "该插件共享连接，不支持单独设置任务代理".to_owned(),
            ));
        }
        store::set_task_proxy(&tx, id, proxy.as_ref())?;
        task.proxy = crate::TaskProxy(proxy);
        // 全部探测失败时按原始输入重新探测。已有可选视频时保留选择，不重新发请求。
        if task.status == Status::Waiting(crate::Ask::Stream)
            && lock(&self.shared.offers).get(&id).is_some_and(|asked| {
                matches!(&asked.offer, Offer::Streams(options) if options.iter().all(|item| item.probed.is_err()))
            })
        {
            let _entered = self.runtime().enter();
            return self.shared.begin_flow(tx, applied, task, prepare::Entry::Headers, false);
        }
        self.shared.commit(tx, applied)?;
        self.shared.events.send(Event::Changed {
            task: Box::new(task.clone()),
        });
        Ok(task)
    }

    /// 为任务记下或清除期望的文件哈希（支持 32 位 MD5 或 64 位 SHA-256 十六进制串，空白串视为清除）。
    /// 带期望哈希的任务在跨地址换源时可走二级抽样复核，且下载完成后无论全局校验模式是否关闭都会强制执行全文件哈希终验。
    pub fn set_expected_checksum(
        &self,
        id: TaskId,
        expected: Option<String>,
    ) -> Result<Task, Error> {
        let normalized = match expected {
            None => None,
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    let (_, hex) = crate::checksum::parse_expected(trimmed).ok_or_else(|| {
                        Error::InvalidInput(
                            "期望哈希值必须是有效的 32 位 MD5 或 64 位 SHA-256 十六进制串"
                                .to_owned(),
                        )
                    })?;
                    Some(hex)
                }
            }
        };
        let updated = {
            let mut store = lock(&self.shared.store);
            if self.shared.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            let updated = self.shared.write_in(&mut store, |tx| {
                store::set_expected_checksum(tx, id, normalized.as_deref())
            })?;
            self.shared.events.send(Event::Changed {
                task: Box::new(updated.clone()),
            });
            updated
        };
        if updated.status == Status::Done && normalized.is_some() {
            self.shared.maybe_start_checksum(&updated);
        }
        Ok(updated)
    }

    /// 换掉停着的任务（暂停、失败，或还没定下、在等用户）的请求头，之后继续时照它请求。名与值不合要求（见
    /// [`check_option_header`]）、或任务没有请求头（BT、云离线，来源是磁力链接或种子文件的）的报
    /// [`Error::InvalidInput`]；任务在运行（含准备中、停在网页上等用户：后者换请求头经 [`Answer::Headers`]）或正在放弃时报 [`Error::Running`]、[`Error::Discarding`]，已完成、
    /// 放弃没做完的报 [`Error::AlreadyDone`]、[`Error::DiscardUnfinished`]。
    pub fn set_headers(&self, id: TaskId, headers: Vec<(String, String)>) -> Result<(), Error> {
        for (name, value) in &headers {
            check_option_header(name, value).map_err(Error::InvalidInput)?;
        }
        self.shared.change(|tx| {
            let mut task = self.shared.stopped(tx, id)?;
            if !task.can_edit_headers() {
                return Err(Error::InvalidInput(format!("{id}没有请求头")));
            }
            if task.spec.web().is_some() {
                web_task::check_headers(&headers)?;
            }
            if headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("cookie"))
            {
                self.shared.remove_extension_cookies(id);
            }
            task.spec.headers = self
                .shared
                .persist_headers_respecting_ephemeral(tx, id, headers)?;
            Ok(task)
        })?;
        lock(&self.shared.scoped_cookies).remove(&id);
        if lock(&self.shared.unconfirmed_sources).remove(&id).is_some() {
            self.shared.events.send(Event::SourceUnconfirmed {
                id,
                unconfirmed: None,
            });
        }
        Ok(())
    }

    /// 暂停：取消运行中的任务，保留任务目录；停下后状态为 [`Status::Paused`]。排队中的任务（[`Status::Queued`]）立即
    /// 改为暂停并保留原队列顺位。准备中的任务停掉在做的那一步，之后继续时从头准备；停在网页上等用户的任务同样。没在运行
    /// 且没在排队时什么也不做。
    pub fn pause(&self, id: TaskId) {
        // 先拿 store 锁再查 running，与 resume_in / close 锁序一致，消除排队任务刚出队启动时的 TOCTOU 暂停丢失
        let mut store = lock(&self.shared.store);
        if let Some(running) = lock(&self.shared.running).get(&id) {
            running.control.cancel();
            return;
        }
        if lock(&self.shared.discarding).contains(&id) {
            return;
        }
        if let Ok(task) = self.shared.task_in(&mut store, id)
            && matches!(
                task.status,
                Status::Queued | Status::Waiting(crate::Ask::Page(_))
            )
        {
            if lock(&self.shared.offers).remove(&id).is_some() {
                self.shared.events.send(Event::Stage { id, stage: None });
            }
            let ending = Ending::of(Status::Paused);
            let saved = self.shared.save_in(&mut store, id, &ending);
            self.shared
                .announce_in(&mut store, id, ending, None, Vec::new(), saved);
        }
    }

    /// 停止录制：把已列出的分片下完后写出（见 [`JobControl::stop`]）。没在运行时、或任务是点播或文件时什么也不做。
    pub fn stop(&self, id: TaskId) {
        if let Some(running) = lock(&self.shared.running).get(&id) {
            running.control.stop();
        }
    }

    /// 放弃任务：在运行就先取消并等它停下，把状态记为 [`Status::DiscardUnfinished`]，再删掉任务目录（见 [`Engine::discard`]；
    /// BT 任务为 libtorrent 建的文件、空了的目录与存部分块的 `.parts` 文件）与存储里的记录；返回留下的东西（BT 任务
    /// 没有）。还没定下的任务磁盘上没有东西，停下后直接删记录。删了记录发 [`Event::Removed`]。
    /// 任务目录没删干净时记录留着，报 [`Error::WorkDirLeft`]（BT 任务的文件没删干净时报 [`Error::ContentLeft`]）；目录删了而记录没删掉时报 [`Error::RecordNotDeleted`]；
    /// 30 秒内做不完报 [`Error::TimedOut`]（之后再放弃从做到的地方接着做）。做完之前任务记为正在放弃，继续与移除都报
    /// [`Error::Discarding`]，再放弃一次同样报这个错误。返回的句柄在任何执行器上都可等待。
    pub fn discard(&self, id: TaskId) -> JoinHandle<Result<Vec<Leftover>, Error>> {
        self.shared.stream.revoke_task(id);
        self.discard_in(id, &mut lock(&self.shared.store))
    }

    fn discard_in(
        &self,
        id: TaskId,
        _store: &mut store::Store,
    ) -> JoinHandle<Result<Vec<Leftover>, Error>> {
        let stopped = {
            if !lock(&self.shared.discarding).insert(id) {
                return self
                    .runtime()
                    .spawn(async move { Err(Error::Discarding(id)) });
            }
            self.shared.events.send(Event::Discarding { id });
            lock(&self.shared.running).get(&id).map(|running| {
                running.control.cancel();
                running.stopped.clone()
            })
        };
        let guard = DiscardGuard {
            id,
            shared: self.shared.clone(),
        };
        let _entered = self.runtime().enter();
        self.shared.tracker.spawn(async move {
            let shared = guard.shared.clone();
            let discarding = run_discard(id, &shared, stopped);
            let result = tokio::time::timeout(DISCARD_TIMEOUT, discarding)
                .await
                .unwrap_or_else(|_| {
                    Err(Error::TimedOut {
                        action: crate::TimeoutAction::Discard(id),
                        after: DISCARD_TIMEOUT,
                    })
                });
            let _store = lock(&shared.store);
            drop(guard);
            shared.events.send(Event::Discarded {
                id,
                result: result.as_ref().cloned().map_err(ToString::to_string),
            });
            result
        })
    }

    /// 向进程内诊断日志缓冲区追加一条运行日志（写入前立即做全向量脱敏）。
    pub fn record_diagnostic_log(&self, category: &str, message: &str) {
        self.shared.events.record_log(category, message);
    }

    /// 导出脱敏后的诊断包（`.zip` 归档）至 `dest`。
    ///
    /// 锁序严格分离：分步独立拍内存与存储快照，持锁期间不做任何磁盘压缩或目录扫描；
    /// 物理路径层统一排除 `<plugins_root>/installed/*/data/**`、`cache/**`、`verified/**`、
    /// `<plugins_root>/staging/**` 及原始数据库与控制文件。
    /// 返回当前时刻生效的并发上限、全局限速与命中时段规则。
    pub fn effective_limits(&self) -> Result<crate::EffectiveLimits, Error> {
        let settings = self.settings()?;
        Ok(effective_limits(&settings))
    }

    /// 当前是否因直播录制码率占满有效总限速而导致普通非直播任务被压低速率。
    pub fn live_throttling_normal(&self) -> bool {
        self.shared.live_throttling_normal.load(Ordering::Relaxed)
    }

    /// 设置或清除单个任务的定时开始时刻（Unix 秒）。
    ///
    /// 仅暂停或排队中的任务可设置定时；对排队中的任务设置定时会将其转为暂停等待预约时刻。
    pub fn set_task_schedule(&self, id: TaskId, start_at: Option<i64>) -> Result<Task, Error> {
        if let Some(ts) = start_at
            && ts <= 0
        {
            return Err(Error::InvalidInput("定时开始时刻必须大于 0".to_owned()));
        }
        let mut store = lock(&self.shared.store);
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let tx = store.transaction()?;
        let applied = self.shared.apply_unsaved(&tx)?;
        let mut task = self.shared.stopped(&tx, id)?;
        if start_at.is_some() && !matches!(task.status, Status::Paused | Status::Queued) {
            return Err(Error::InvalidInput(
                "仅暂停或排队中的任务可设置定时开始".to_owned(),
            ));
        }
        if start_at.is_some() && task.status == Status::Queued {
            task.status = Status::Paused;
            store::set_status(&tx, id, &task.status)?;
        }
        task.scheduled_at = start_at;
        store::set_task_scheduled_at(&tx, id, start_at)?;
        self.shared.commit(tx, applied)?;
        if start_at.is_some() {
            // 在持有 store 锁期间置位，避免与 run_scheduler 清零竞态
            self.shared
                .has_scheduled_tasks
                .store(true, Ordering::Release);
            let mut aq = lock(&self.shared.after_queue);
            if aq.action != crate::AfterQueueAction::None {
                aq.clear_countdown();
            }
        }
        drop(store);
        self.shared.events.send(Event::Changed {
            task: Box::new(task.clone()),
        });
        self.shared.schedule_wake.notify_one();
        Ok(task)
    }

    /// 读取当前「全部必选任务完成后睡眠/关机」状态快照。
    pub fn after_queue_state(&self) -> crate::AfterQueueState {
        lock(&self.shared.after_queue).snapshot()
    }

    /// 设置会话级「全部必选任务完成后睡眠/关机」动作（设为 `None` 即关闭并取消任何倒计时）。
    pub fn set_after_queue_action(
        &self,
        action: crate::AfterQueueAction,
    ) -> crate::AfterQueueState {
        let state = {
            let mut aq = lock(&self.shared.after_queue);
            self.shared.events.reset_after_queue_signals();
            aq.action = action;
            aq.completed_any = false;
            aq.had_failure_or_wait = false;
            aq.checksum_failures = 0;
            aq.countdown_deadline = None;
            aq.countdown_secs = None;
            aq.blocked_reasons.clear();
            aq.snapshot()
        };
        self.shared.events.send(Event::AfterQueueChanged {
            state: state.clone(),
        });
        self.shared.schedule_wake.notify_one();
        state
    }

    /// 取消正在进行的自动睡眠/关机倒计时并复位动作为关闭。
    pub fn cancel_after_queue_countdown(&self) -> crate::AfterQueueState {
        self.set_after_queue_action(crate::AfterQueueAction::None)
    }

    pub fn export_diagnostics(
        &self,
        dest: &Path,
        context: crate::DiagnosticsContext,
    ) -> Result<crate::DiagnosticsReport, Error> {
        let (data_root, settings, pikpak_configured, tasks, batches) = {
            let mut store = lock(&self.shared.store);
            let data_root = store.path().and_then(Path::parent).map(Path::to_path_buf);
            let tx = store.transaction()?;
            let settings = store::settings(&tx)?;
            let pikpak_configured = store::has_legacy_pikpak_account(&tx)?;
            let tasks = store::list(&tx)?;
            let batches = crate::batch_store::list_batches(&tx)?;
            (data_root, settings, pikpak_configured, tasks, batches)
        };
        let plugins = self.plugins();
        let plugin_repos = self.plugin_repos();
        let plugin_sites = self.plugin_sites();
        let plugins_root = self.shared.plugins.home_root().to_path_buf();
        let data_root = data_root.or_else(|| plugins_root.parent().map(Path::to_path_buf));
        let incognito_tasks: HashSet<TaskId> = lock(&self.shared.ephemeral_headers)
            .keys()
            .copied()
            .collect();
        let memory_logs = self.shared.events.snapshot_logs();

        let snapshot = crate::diagnostics::ExportSnapshot {
            data_root,
            plugins_root,
            settings,
            pikpak_configured,
            plugins,
            plugin_repos,
            plugin_sites,
            tasks,
            incognito_tasks,
            batches,
            memory_logs,
        };
        let report = crate::diagnostics::write_bundle(dest, snapshot, context)?;
        self.shared.events.record_log(
            "diagnostics",
            &format!(
                "exported entries={} crash_logs={} failed_tasks={} bytes={}",
                report.entries.len(),
                report.crash_logs,
                report.failed_tasks,
                report.bytes
            ),
        );
        Ok(report)
    }
}

impl Drop for Service {
    /// 还没 [`Service::close`] 时先关闭，再关掉运行时（阻塞线程最多等 2 秒）；没停下的任务随运行时丢弃。
    fn drop(&mut self) {
        if !self.shared.closed.load(Ordering::Relaxed) {
            // 释放时没有调用方能处理补写的错误，结果见 close 的说明；要知道结果的调用方先调 close
            let _unsaved = self.close();
        }
        let runtime = self.runtime.take().expect("运行时只在这里取走");
        runtime.shutdown_timeout(CLOSE_TIMEOUT);
    }
}

/// 放弃中的登记：放弃做完、超时，或运行时关闭时随任务一起丢弃，都从放弃中集合里去掉。
struct DiscardGuard {
    id: TaskId,
    shared: Arc<Shared>,
}

impl Drop for DiscardGuard {
    fn drop(&mut self) {
        lock(&self.shared.discarding).remove(&self.id);
    }
}

/// 单次合并拉取公共 tracker 列表的结果。
struct PublicFetchOutcome {
    /// 已成功拉取并合并去重的 tracker 地址（非空）
    trackers: Vec<String>,
    /// 全部来源分组是否均已成功拉取（仅全齐时才覆盖持久化缓存并停止后台重试）
    complete: bool,
}

/// 用下载代理拉取公共 tracker 合并列表；若有分组失败且已配 BT 代理（且与下载代理不同），仅对失败分组回退经 BT 代理补拉并合并。
async fn fetch_public_once(
    engine: &Engine,
    groups: &[Vec<Url>],
    download_proxy: &Proxy,
    bt_proxy: Option<&Url>,
) -> Result<PublicFetchOutcome, String> {
    let mut first = public_trackers::fetch_groups(engine, groups, download_proxy).await;
    if !first.failed_groups.is_empty()
        && let Some(bt_url) = bt_proxy
    {
        let fallback = Proxy::Url(bt_url.clone());
        if &fallback != download_proxy {
            let second =
                public_trackers::fetch_groups(engine, &first.failed_groups, &fallback).await;
            public_trackers::merge_dedup(&mut first.trackers, second.trackers);
            if second.failed_groups.is_empty() {
                first.failed_groups.clear();
                first.errors.clear();
            } else {
                first.failed_groups = second.failed_groups;
                if !second.errors.is_empty() {
                    first.errors.push(format!(
                        "经 BT 代理回退仍失败：{}",
                        second.errors.join("；")
                    ));
                }
            }
        }
    }
    if first.trackers.is_empty() {
        return Err(first.errors.join("；"));
    }
    Ok(PublicFetchOutcome {
        trackers: first.trackers,
        complete: first.failed_groups.is_empty(),
    })
}

/// 从 `groups` 合并拉取公共 tracker 列表（下载代理部分或全部失败时回退 BT 代理），全齐后原子持久化到本地缓存并交付 BT 引擎；
/// 部分成功时先交付使用但不覆盖磁盘完整缓存，继续退避补齐；全失败或未全齐时隔一阵再取（[`public_trackers::FIRST_RETRY`] 起每次翻倍），
/// 其间代理设置改了即刻再取、间隔从头算；全部取齐或服务已释放即止。
async fn fetch_public_trackers(shared: Weak<Shared>, engine: Engine, groups: Vec<Vec<Url>>) {
    let mut wait = public_trackers::FIRST_RETRY;
    loop {
        let proxies = match shared.upgrade() {
            Some(shared) => {
                let mut store = lock(&shared.store);
                store
                    .transaction()
                    .and_then(|tx| store::settings(&tx))
                    .map(|settings| (settings.proxy, settings.torrent_proxy))
            }
            None => return,
        };
        let fetched = match proxies {
            Ok((download_proxy, bt_proxy)) => {
                fetch_public_once(&engine, &groups, &download_proxy, bt_proxy.as_ref()).await
            }
            Err(error) => Err(format!("无法读取代理设置：{error}")),
        };
        let Some(shared) = shared.upgrade() else {
            return;
        };
        match fetched {
            Ok(outcome) => {
                let complete = outcome.complete;
                shared.apply_public_outcome(outcome).await;
                if complete {
                    return;
                }
            }
            Err(why) => shared.bt.set_public(PublicTrackers::Failed(why)),
        }
        // 等的时候不持有服务
        let proxy_changed = shared.proxy_changed.clone();
        drop(shared);
        let changed = tokio::select! {
            () = proxy_changed.notified() => true,
            () = tokio::time::sleep(wait) => false,
        };
        wait = if changed {
            public_trackers::FIRST_RETRY
        } else {
            (wait * 2).min(public_trackers::LAST_RETRY)
        };
    }
}

/// 定期将运行中 BT 会话的 DHT 路由表状态写回 SQLite，降低异常退出后的冷启动耗时。
async fn persist_dht_loop(shared: Weak<Shared>) {
    let mut ticks = tokio::time::interval_at(
        tokio::time::Instant::now() + DHT_FIRST_SAVE,
        DHT_SAVE_INTERVAL,
    );
    loop {
        ticks.tick().await;
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let Some(engine) = shared.bt.existing() else {
            return;
        };
        // 等待统计刷新且仅在 DHT 路由表节点数大于 0 时落库，避免离线/无 UDP 代理时以空表覆盖已有缓存
        if let Ok(Some(bytes)) = engine.snapshot_dht_if_populated().await {
            let _saved = shared.write(|tx| store::set_torrent_dht(tx, &bytes));
        }
    }
}

/// [`Handle::discard`] 的步骤：等任务停下、删任务目录、删存储里的记录。
async fn run_discard(
    id: TaskId,
    shared: &Arc<Shared>,
    stopped: Option<watch::Receiver<bool>>,
) -> Result<Vec<Leftover>, Error> {
    if let Some(mut stopped) = stopped {
        // 运行登记释放时先置为 true 再丢弃发送端，等到值或发送端已丢弃都说明任务已停下
        let _stopped = stopped.wait_for(|done| *done).await;
    }
    // 若运行中任务在收到取消信号前恰好已完成（Status::Done，含 unsaved 叠加态），绝不能删除磁盘上的用户成品文件，转为停止做种并仅移除记录
    let is_done = {
        let mut store = lock(&shared.store);
        let task = shared.task_in(&mut store, id)?;
        task.status == Status::Done
    };
    if is_done {
        if let Some(mut ended) = shared.stop_seeding(id)? {
            let _ = ended.wait_for(|done| *done).await;
        }
        shared.forget_inner(id, true)?;
        return Ok(Vec::new());
    }
    // 还没定下的任务磁盘上没有东西（取种子信息加进会话的种子已随那一轮准备停下而移除）
    let pending = {
        let mut store = lock(&shared.store);
        let discarding = lock(&shared.discarding).clone();
        let (pending, effects) = shared.write_in(&mut store, |tx| {
            let task = store::get(tx, id)?.ok_or(Error::NotFound(id))?;
            if task.spec.pending().is_none() {
                return Ok((false, None));
            }
            let effects = shared.delete_task_with_batch_cleanup_in_tx(tx, id, &discarding)?;
            Ok((true, Some(effects)))
        })?;
        if pending {
            lock(&shared.offers).remove(&id);
            if let Some(effects) = effects {
                shared.emit_task_deleted(id, effects);
            }
        }
        pending
    };
    if pending {
        return Ok(Vec::new());
    }
    // 先记为放弃没做完：之后被打断、超时或删不掉记录，任务都停在这个状态，不能继续，只能再放弃
    let task = {
        let mut store = lock(&shared.store);
        let task = shared.write_in(&mut store, |tx| {
            store::set_status(tx, id, &Status::DiscardUnfinished)?;
            store::get(tx, id)?.ok_or(Error::NotFound(id))
        })?;
        if lock(&shared.offers).remove(&id).is_some() {
            shared.events.send(Event::Stage { id, stage: None });
        }
        shared.events.send(Event::Changed {
            task: Box::new(task.clone()),
        });
        task
    };
    if task.spec.flv_live().is_some() {
        let work_dir = task.work_dir.clone();
        let seg_paths: Vec<PathBuf> = task
            .flv_segments
            .iter()
            .map(|seg| seg.path.clone())
            .collect();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            for path in &seg_paths {
                remove_single_managed_file(path)?;
            }
            if let Some(dir) = work_dir.as_deref()
                && let Err(err) = std::fs::remove_dir_all(dir)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return Err(format!("删除工作目录 {} 失败：{err}", dir.display()));
            }
            Ok(())
        })
        .await
        .expect("删除 HTTP-FLV 未完成文件不会 panic")
        .map_err(|reason| Error::ContentLeft {
            id,
            cause: Box::new(Error::InvalidInput(reason)),
        })?;
        return shared
            .remove(id)
            .map(|()| Vec::new())
            .map_err(|cause| Error::RecordNotDeleted {
                id,
                leftovers: Vec::new(),
                cause: Box::new(cause),
            });
    }
    if task.spec.web().is_some() {
        shared.discard_web(&task).await?;
        return shared
            .remove(id)
            .map(|()| Vec::new())
            .map_err(|cause| Error::RecordNotDeleted {
                id,
                leftovers: Vec::new(),
                cause: Box::new(cause),
            });
    }
    if let Some(spec) = task.spec.cloud() {
        shared
            .discard_cloud(id, spec, task.work_dir.as_deref())
            .await?;
        return shared
            .remove(id)
            .map(|()| Vec::new())
            .map_err(|cause| Error::RecordNotDeleted {
                id,
                leftovers: Vec::new(),
                cause: Box::new(cause),
            });
    }
    if let Some(spec) = task.spec.torrent() {
        let resume = {
            let mut store = lock(&shared.store);
            let tx = store.transaction()?;
            store::torrent_resume(&tx, id)?
        };
        let engine = shared.bt_engine()?;
        torrent::delete(engine, &spec.info_hash, &resume.data, &spec.root)
            .await
            .map_err(|cause| Error::ContentLeft {
                id,
                cause: Box::new(cause),
            })?;
        return shared
            .remove(id)
            .map(|()| Vec::new())
            .map_err(|cause| Error::RecordNotDeleted {
                id,
                leftovers: Vec::new(),
                cause: Box::new(cause),
            });
    }
    let leftovers = match task.work_dir {
        // 放弃超时时这个 future 被丢弃，核心在步与步之间停下，再放弃时从做到的地方接着做
        Some(work_dir) => {
            shared
                .engine
                .discard(&work_dir, Unsettled::Fail, &CancellationToken::new())
                .await?
        }
        None => Vec::new(),
    };
    if leftovers
        .iter()
        .any(|leftover| leftover.kind == LeftoverKind::WorkDir)
    {
        return Err(Error::WorkDirLeft { id, leftovers });
    }
    // 核心报出的残留已没有记录，只在这里报一次，删不掉记录时也要带着
    if let Err(cause) = shared.remove(id) {
        return Err(Error::RecordNotDeleted {
            id,
            leftovers,
            cause: Box::new(cause),
        });
    }
    Ok(leftovers)
}

/// 运行中任务的登记：任务停下（或运行时关闭时收尾的任务被丢弃）时从运行表里去掉，并告诉等它停下的放弃。
struct RunningGuard {
    id: TaskId,
    /// 见 [`Running::serial`]
    serial: u64,
    shared: Arc<Shared>,
    stopped: watch::Sender<bool>,
    /// 登记的时刻：停下时算这次运行了多久
    started: Instant,
}

impl RunningGuard {
    /// 任务停下时把这次运行了多久、完成的时刻（状态为 [`Status::Done`] 时）记进 `ending`。
    fn stamp(&self, ending: &mut Ending) {
        ending.ran = self.started.elapsed();
        if ending.status == Status::Done {
            ending.finished_at = Some(unix_now());
        }
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        let removed = {
            let mut running = lock(&self.shared.running);
            let mine = running
                .get(&self.id)
                .is_some_and(|running| running.serial == self.serial);
            mine.then(|| running.remove(&self.id)).flatten()
        };
        // 登记里的网页名额在 `running` 锁外让出（各把锁之间不嵌套）；被顶掉后留着的那个也在这里让出（收尾时已让出
        // 的不在了）
        drop(removed);
        let retired = lock(&self.shared.retired).remove(&self.serial);
        drop(retired);
        self.stopped.send_replace(true);
    }
}

/// 现在的时刻，Unix 秒。
fn unix_now() -> i64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("系统时钟不早于 1970 年");
    i64::try_from(since.as_secs()).expect("Unix 秒远小于 i64 的上限")
}

impl Shared {
    /// 在一个事务里先补写没写进去的结束状态，再做 `f`，然后提交（见 [`Shared::commit`]）。
    fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T, Error>) -> Result<T, Error> {
        self.write_in(&mut lock(&self.store), f)
    }

    /// 同 [`Shared::write`]，调用方已持着 `store` 锁。
    fn write_in<T>(
        &self,
        store: &mut Store,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let tx = store.transaction()?;
        let applied = self.apply_unsaved(&tx)?;
        let value = f(&tx)?;
        self.commit(tx, applied)?;
        Ok(value)
    }

    /// 同 [`Shared::write`]，`f` 给出改了之后的任务：提交后在 `store` 锁内发 [`Event::Changed`]，返回它。
    fn change(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<Task, Error>,
    ) -> Result<Task, Error> {
        let mut store = lock(&self.store);
        let task = self.write_in(&mut store, f)?;
        self.events.send(Event::Changed {
            task: Box::new(task.clone()),
        });
        Ok(task)
    }

    /// 在已有事务内删任务并带条目级账号作用域与仅内存私密头重算引用该任务的预览批次。
    fn delete_task_with_batch_cleanup_in_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,
        id: TaskId,
        discarding: &HashSet<TaskId>,
    ) -> Result<store::TaskDeleteBatchEffects, Error> {
        let item_ephemeral = lock(&self.ephemeral_batch_headers).clone();
        let task_ephemeral = lock(&self.ephemeral_headers).clone();
        store::delete_with_batch_cleanup_with(
            tx,
            id,
            discarding,
            &item_ephemeral,
            &task_ephemeral,
            |batch| self.batch_item_account_scopes(batch),
        )
    }

    /// 删掉任务 `id` 的记录，在 `store` 锁内同步发出 [`Event::Removed`] 及关联批次的 [`Event::BatchRemoved`] / [`Event::BatchChanged`]。
    fn remove(&self, id: TaskId) -> Result<(), Error> {
        let mut store = lock(&self.store);
        let discarding = lock(&self.discarding).clone();
        let effects = self.write_in(&mut store, |tx| {
            self.delete_task_with_batch_cleanup_in_tx(tx, id, &discarding)
        })?;
        self.emit_task_deleted(id, effects);
        Ok(())
    }

    fn emit_task_deleted(&self, id: TaskId, effects: store::TaskDeleteBatchEffects) {
        self.stream.revoke_task(id);
        self.clear_ephemeral(id);
        self.postprocess.remove_task_binding(id);
        lock(&self.browsing_pages).remove(&id);
        lock(&self.offers).remove(&id);
        self.events.send(Event::Removed { id });
        if let Some(batch_id) = effects.removed_batch {
            self.events.send(Event::BatchRemoved { id: batch_id });
        }
        for batch in effects.changed_batches {
            self.announce_batch(batch);
        }
    }

    /// 合并任务的持久化请求头与私密窗口的仅内存敏感头（严禁混入扩展授权 Cookie，专供写回任务库前的基底合并）。
    pub(super) fn persistent_base_headers(
        &self,
        id: TaskId,
        base: &[(String, String)],
    ) -> Vec<(String, String)> {
        let ephemeral = lock(&self.ephemeral_headers);
        match ephemeral.get(&id) {
            Some(secret) => crate::browser::merge_ephemeral_headers(base, secret),
            None => base.to_vec(),
        }
    }

    /// 仅按目标 `target_url` 精准融合本任务内存中已授权的扩展 Cookie（严格校验站点、协议、域名与路径），
    /// 绝不读取私密窗口的 `ephemeral_headers`，用于探测尚未定稿或跨源候选流时防止私密敏感头外泄。
    pub(super) fn with_extension_cookies_for_url(
        &self,
        id: TaskId,
        target_url: &Url,
        base: &[(String, String)],
    ) -> Vec<(String, String)> {
        let mut merged = base.to_vec();
        let ext_header = lock(&self.extension_cookies).get(&id).map(|ext| {
            crate::browser::filter_extension_cookies_for_url(
                &ext.site,
                ext.authorized_https,
                target_url,
                &ext.cookies,
            )
            .0
        });
        if let Some(cookie_header) = ext_header
            && !cookie_header.is_empty()
        {
            merged = crate::browser::merge_ephemeral_headers(
                &merged,
                &[("Cookie".to_owned(), cookie_header)],
            );
        }
        merged
    }

    /// 合并任务的持久化请求头、私密窗口的仅内存敏感头以及与 `target_url` 匹配的扩展授权普通窗口 Cookie（仅内存，不落盘）。
    pub(super) fn effective_headers(
        &self,
        id: TaskId,
        target_url: &Url,
        base: &[(String, String)],
    ) -> Vec<(String, String)> {
        let persistent = self.persistent_base_headers(id, base);
        self.with_extension_cookies_for_url(id, target_url, &persistent)
    }

    /// 若任务持有结构化域 Cookie，将其封装为 `ScopedCookieStore` 注入 `source.http.cookies`，
    /// 并按 `hs-m3u8-core` 契约剥离 `source.http.headers` 中的 `Cookie` 头（Cookie 已全部并入存储）。
    pub(super) fn apply_task_cookies(
        &self,
        id: TaskId,
        source: &mut Source,
    ) -> Option<Arc<crate::browser::ScopedCookieStore>> {
        let store = self.cookie_store_for_task(id, &source.url, &source.http.headers)?;
        source
            .http
            .headers
            .retain(|(k, _)| !k.eq_ignore_ascii_case("cookie"));
        source.http.cookies = Some(Arc::clone(&store) as Arc<dyn hs_m3u8_core::CookieStore>);
        Some(store)
    }

    /// 构造传给 `hs-m3u8` 与 `file.rs` 的域作用域 Cookie 存储（仅当任务持有结构化域 Cookie 时启用，零额外开销）。
    pub(super) fn cookie_store_for_task(
        &self,
        id: TaskId,
        target_url: &Url,
        effective_headers: &[(String, String)],
    ) -> Option<Arc<crate::browser::ScopedCookieStore>> {
        let mut combined: Vec<solen_plugin::Cookie> = lock(&self.scoped_cookies)
            .get(&id)
            .map(|scoped| {
                crate::browser::filter_extension_cookies_for_url(
                    &scoped.site,
                    scoped.authorized_https,
                    target_url,
                    &scoped.cookies,
                )
                .1
            })
            .unwrap_or_default();
        if let Some(ext) = lock(&self.extension_cookies).get(&id) {
            let (_, ext_matched) = crate::browser::filter_extension_cookies_for_url(
                &ext.site,
                ext.authorized_https,
                target_url,
                &ext.cookies,
            );
            if !ext_matched.is_empty() {
                combined.retain(|c| !ext_matched.iter().any(|e| e.name == c.name));
                combined.extend(ext_matched);
            }
        }
        if combined.is_empty() {
            return None;
        }
        Some(Arc::new(
            crate::browser::ScopedCookieStore::from_browser_cookies(
                target_url,
                &combined,
                effective_headers,
            ),
        ))
    }

    /// 构造传给沙盒内插件标准输入的结构化 Cookie 列表：仅融合与 `url` 站点、协议、子域与路径匹配的扩展授权 Cookie。
    pub(super) fn effective_plugin_cookies(
        &self,
        id: Option<TaskId>,
        url: &Url,
        effective_headers: &[(String, String)],
    ) -> Vec<solen_plugin::Cookie> {
        let mut cookies = web_task::cookies(url, effective_headers);
        if let Some(task_id) = id {
            if let Some(scoped_matched) = lock(&self.scoped_cookies).get(&task_id).map(|scoped| {
                crate::browser::filter_extension_cookies_for_url(
                    &scoped.site,
                    scoped.authorized_https,
                    url,
                    &scoped.cookies,
                )
                .1
            }) && !scoped_matched.is_empty()
            {
                cookies.retain(|existing| !scoped_matched.iter().any(|c| c.name == existing.name));
                cookies.extend(scoped_matched);
            }
            if let Some(ext_cookies) = lock(&self.extension_cookies).get(&task_id).map(|ext| {
                crate::browser::filter_extension_cookies_for_url(
                    &ext.site,
                    ext.authorized_https,
                    url,
                    &ext.cookies,
                )
                .1
            }) && !ext_cookies.is_empty()
            {
                cookies.retain(|existing| !ext_cookies.iter().any(|c| c.name == existing.name));
                cookies.extend(ext_cookies);
            }
        }
        cookies
    }

    /// 该任务是否在内存中持有扩展授权 Cookie（定稿落盘前作额外零落盘防护）。
    pub(super) fn has_extension_cookies(&self, id: TaskId) -> bool {
        lock(&self.extension_cookies).contains_key(&id)
    }

    /// 该任务是否在内存中持有浏览器交接附带的结构化域 Cookie。
    pub(super) fn has_scoped_cookies(&self, id: TaskId) -> bool {
        lock(&self.scoped_cookies).contains_key(&id)
    }

    /// 移除指定任务的内存扩展 Cookie（若有）并通知浏览器状态变化。
    pub(super) fn remove_extension_cookies(&self, id: TaskId) {
        lock(&self.scoped_cookies).remove(&id);
        if lock(&self.extension_cookies).remove(&id).is_some() {
            self.events.send(Event::BrowserChanged);
        }
    }

    /// 任务主 URL 变更后校验内存扩展 Cookie 与域 Cookie 是否仍与新 URL 同站且未降级；不匹配时立即清除。
    pub(super) fn retain_extension_cookies_for_url(&self, id: TaskId, target_url: &Url) {
        let ext_mismatch = lock(&self.extension_cookies).get(&id).is_some_and(|ext| {
            !crate::browser::extension_site_matches_url(&ext.site, ext.authorized_https, target_url)
        });
        let scoped_mismatch = lock(&self.scoped_cookies).get(&id).is_some_and(|scoped| {
            !crate::browser::extension_site_matches_url(
                &scoped.site,
                scoped.authorized_https,
                target_url,
            )
        });
        if ext_mismatch && lock(&self.extension_cookies).remove(&id).is_some() {
            self.events.send(Event::BrowserChanged);
        }
        if scoped_mismatch {
            lock(&self.scoped_cookies).remove(&id);
        }
    }

    /// 当前是否已连接至少一个支持 `site_cookies` 的有效扩展。
    pub(super) fn has_site_cookie_extension(&self) -> bool {
        lock(&self.browser_connections).values().any(|conn| {
            conn.site_cookies
                && !crate::browser::is_extension_version_outdated(
                    &conn.version,
                    crate::MIN_EXTENSION_VERSION,
                )
        })
    }

    fn touch_cookie_poller(&self, poller_id: &str) {
        let now = Instant::now();
        let mut pollers = lock(&self.cookie_pollers);
        pollers
            .retain(|_, last_seen| now.saturating_duration_since(*last_seen) <= COOKIE_POLLER_TTL);
        pollers.insert(poller_id.to_owned(), now);
    }

    pub(super) fn live_cookie_poller_count(&self) -> usize {
        let now = Instant::now();
        let mut pollers = lock(&self.cookie_pollers);
        pollers
            .retain(|_, last_seen| now.saturating_duration_since(*last_seen) <= COOKIE_POLLER_TTL);
        pollers.len()
    }

    fn take_queries_for_poller(&self, poller_id: &str) -> Vec<crate::ExtensionCookieQuery> {
        let now = Instant::now();
        let mut pending = lock(&self.pending_cookie_queries);
        let mut out = Vec::new();
        for entry in pending.values_mut() {
            if out.len() >= MAX_PUSH_COOKIE_BATCH {
                break;
            }
            if entry.dispatched_pollers.contains(poller_id) {
                continue;
            }
            entry.dispatched_pollers.insert(poller_id.to_owned());
            entry.dispatched_at = Some(now);
            out.push(entry.query.clone());
        }
        out
    }

    /// 任务准备/解析前通过活跃扩展 `cookie_push` 通道静默预取普通窗口目标 URL 的匹配 Cookie（纯内存，超时不阻塞）。
    pub(super) async fn prefetch_extension_cookies_for_task(
        &self,
        id: TaskId,
        target_url: &Url,
        source_url: Option<&Url>,
        cancel: &CancellationToken,
    ) -> bool {
        if self.is_ephemeral(id) || cancel.is_cancelled() {
            return false;
        }
        let expected_pollers = self.live_cookie_poller_count();
        if expected_pollers == 0 {
            return false;
        }
        let Some(site) = crate::browser::cookie_auth_site_label(target_url) else {
            return false;
        };
        let seq = self.cookie_query_seq.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("solen-auto-cookie-{seq}");
        let query = crate::ExtensionCookieQuery {
            request_id: request_id.clone(),
            task_id: id,
            site,
            url: target_url.clone(),
            source_url: source_url.cloned(),
        };
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = lock(&self.pending_cookie_queries);
            while pending.len() >= MAX_PENDING_COOKIE_QUERIES {
                let Some(oldest_key) = pending.keys().next().cloned() else {
                    break;
                };
                pending.remove(&oldest_key);
            }
            pending.insert(
                request_id.clone(),
                PendingCookieQuery {
                    query,
                    target: CookieQueryTarget::AutoTask {
                        task_id: id,
                        waiter: Some(tx),
                    },
                    dispatched_at: None,
                    dispatched_pollers: HashSet::new(),
                    expected_pollers,
                    responded_empty_pollers: HashSet::new(),
                    anonymous_empty_replies: 0,
                },
            );
        }
        self.cookie_query_notify.notify_waiters();
        let outcome = tokio::select! {
            res = rx => res.unwrap_or(false),
            () = tokio::time::sleep(AUTO_COOKIE_PREFETCH_TIMEOUT) => false,
            () = cancel.cancelled() => false,
        };
        lock(&self.pending_cookie_queries).remove(&request_id);
        outcome
    }

    /// 该任务是否为私密窗口来源（需要严禁将敏感请求头写入持久化存储）。
    pub(super) fn is_ephemeral(&self, id: TaskId) -> bool {
        lock(&self.ephemeral_headers).contains_key(&id)
    }

    /// 读取浏览器交接附带的建议文件名（若有）。
    pub(super) fn ephemeral_filename(&self, id: TaskId) -> Option<String> {
        lock(&self.ephemeral_filenames).get(&id).cloned()
    }

    /// 合并预览批次条目的持久化非敏感头与私密窗口仅内存敏感头（同名时以内存敏感头为准）。
    pub(super) fn effective_batch_item_headers(
        &self,
        item_id: crate::BatchItemId,
        base: &[(String, String)],
    ) -> Vec<(String, String)> {
        let ephemeral = lock(&self.ephemeral_batch_headers);
        match ephemeral.get(&item_id) {
            Some(secret) => crate::browser::merge_ephemeral_headers(base, secret),
            None => base.to_vec(),
        }
    }

    /// 批内重复合并后，若被合并条目带有仅内存敏感头而代表条目缺失，将其迁移给代表条目后再清理被合并条目。
    pub(super) fn apply_batch_ephemeral_merges(
        &self,
        merged_into: &[(crate::BatchItemId, crate::BatchItemId)],
        removed_ids: &[crate::BatchItemId],
    ) {
        if merged_into.is_empty() && removed_ids.is_empty() {
            return;
        }
        let mut map = lock(&self.ephemeral_batch_headers);
        for &(removed_id, rep_id) in merged_into {
            if let Some(secret) = map.remove(&removed_id)
                && !secret.is_empty()
            {
                match map.get_mut(&rep_id) {
                    Some(existing) if existing.is_empty() => *existing = secret,
                    None => {
                        map.insert(rep_id, secret);
                    }
                    Some(_) => {}
                }
            }
        }
        for id in removed_ids {
            map.remove(id);
        }
    }

    /// 清理被合并或删除的预览批次条目的仅内存敏感头。
    pub(super) fn remove_batch_item_ephemeral(&self, item_ids: &[crate::BatchItemId]) {
        if item_ids.is_empty() {
            return;
        }
        let mut map = lock(&self.ephemeral_batch_headers);
        for id in item_ids {
            map.remove(id);
        }
    }

    /// 清理整个预览批次的无痕标记与关联条目的仅内存敏感头。
    pub(super) fn clear_batch_ephemeral(
        &self,
        batch_id: crate::BatchId,
        item_ids: &[crate::BatchItemId],
    ) {
        lock(&self.incognito_batches).remove(&batch_id);
        self.remove_batch_item_ephemeral(item_ids);
    }

    /// 读取另存重下新建任务的定制预设（若有）。
    pub(super) fn redownload_preset(&self, id: TaskId) -> Option<replace::RedownloadPreset> {
        lock(&self.redownload_presets).get(&id).cloned()
    }

    /// 若任务属于某个现存批次，在持 `store` 锁状态下同步广播一次 [`Event::BatchChanged`]。
    pub(super) fn emit_batch_changed_in(
        &self,
        store: &mut Store,
        batch_id: Option<crate::BatchId>,
    ) {
        let Some(bid) = batch_id else {
            return;
        };
        if let Ok(tx) = store.transaction()
            && let Ok(Some(batch)) = crate::batch_store::get_batch(&tx, bid)
        {
            self.announce_batch(batch);
        }
    }

    /// 清理该任务仅存内存的私密请求头、建议文件名与换源临时状态。
    pub(super) fn clear_ephemeral(&self, id: TaskId) {
        lock(&self.video_choices).remove(&id);
        lock(&self.private_videos).remove(&id);
        lock(&self.private_pairs).remove(&id);
        lock(&self.ephemeral_headers).remove(&id);
        lock(&self.ephemeral_filenames).remove(&id);
        lock(&self.extension_cookies).remove(&id);
        lock(&self.scoped_cookies).remove(&id);
        lock(&self.pending_cookie_queries).retain(|_, entry| entry.query.task_id != id);
        lock(&self.unconfirmed_sources).remove(&id);
        lock(&self.verified_file_resumes).retain(|(tid, _), _| *tid != id);
        lock(&self.redownload_presets).remove(&id);
        lock(&self.pending_entries).remove(&id);
        lock(&self.pending_account_owners).remove(&id);
    }

    /// 同步未定稿任务的准备入口约束：粘贴普通直连、显式选定插件与契约直下模式持久保留至定稿或用户主动切换网页/请求头。
    pub(super) fn sync_pending_entry_mode(&self, id: TaskId, entry: &prepare::Entry) {
        match entry {
            prepare::Entry::Unclaimed => {
                lock(&self.pending_entries).insert(id, prepare::PendingEntryMode::Unclaimed);
            }
            prepare::Entry::PreferredPlugin(pid) => {
                lock(&self.pending_entries)
                    .insert(id, prepare::PendingEntryMode::PreferredPlugin(pid.clone()));
            }
            prepare::Entry::ContractResolved {
                source_plugin,
                allow_same_plugin_resolve,
            } => {
                lock(&self.pending_entries).insert(
                    id,
                    prepare::PendingEntryMode::ContractResolved {
                        source_plugin: source_plugin.clone(),
                        allow_same_plugin_resolve: *allow_same_plugin_resolve,
                    },
                );
            }
            prepare::Entry::FindPlugin | prepare::Entry::Headers | prepare::Entry::Page => {
                lock(&self.pending_entries).remove(&id);
            }
            _ => {}
        }
    }

    /// 持久化任务请求头时遵守私密窗口边界：若该任务是私密任务，仅把非敏感头写进 `tasks.sqlite`，
    /// 敏感头（Cookie/Authorization 等）更新到纯内存 `ephemeral_headers`；返回实际落库的非敏感头。
    pub(super) fn persist_headers_respecting_ephemeral(
        &self,
        tx: &Transaction<'_>,
        id: TaskId,
        headers: Vec<(String, String)>,
    ) -> Result<Vec<(String, String)>, Error> {
        if self.is_ephemeral(id) {
            let (safe, secret) = crate::browser::split_sensitive_headers(&headers);
            store::set_headers(tx, id, &safe)?;
            lock(&self.ephemeral_headers).insert(id, secret);
            Ok(safe)
        } else {
            store::set_headers(tx, id, &headers)?;
            Ok(headers)
        }
    }

    /// 汇总已安装浏览器的注册状态与扩展连接状态。
    fn collect_browser_statuses(&self) -> Vec<crate::BrowserStatus> {
        let regs = lock(&self.browser_registrations)
            .clone()
            .unwrap_or_default();
        let conns = lock(&self.browser_connections).clone();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (browser, registration) in regs {
            seen.insert(browser);
            let connection = conns.get(&browser).cloned();
            let version_outdated = connection.as_ref().is_some_and(|c| {
                crate::browser::is_extension_version_outdated(
                    &c.version,
                    crate::MIN_EXTENSION_VERSION,
                )
            });
            out.push(crate::BrowserStatus {
                browser,
                installed: true,
                registration,
                connection,
                version_outdated,
            });
        }
        // 若某个未在安装目录探测到的浏览器（例如绿色便携版或沙盒测试）实际连上了 Native Host，也如实列出
        for browser in crate::BrowserKind::ALL {
            if !seen.contains(&browser)
                && let Some(connection) = conns.get(&browser).cloned()
            {
                let version_outdated = crate::browser::is_extension_version_outdated(
                    &connection.version,
                    crate::MIN_EXTENSION_VERSION,
                );
                out.push(crate::BrowserStatus {
                    browser,
                    installed: true,
                    registration: crate::BrowserRegistration::Registered,
                    connection: Some(connection),
                    version_outdated,
                });
            }
        }
        out
    }

    /// 存储里的任务 `id`，停下了而状态还没补写进存储的按停下时的状态；没有时报 [`Error::NotFound`]。
    fn task(&self, id: TaskId) -> Result<Task, Error> {
        self.task_in(&mut lock(&self.store), id)
    }

    /// 同 [`Shared::task`]，调用方已持着 `store` 锁。
    fn task_in(&self, store: &mut Store, id: TaskId) -> Result<Task, Error> {
        let tx = store.transaction()?;
        let mut task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
        if let Some(ending) = lock(&self.unsaved).get(&id) {
            ending.overlay(&mut task);
        }
        if let Some(checksums) = lock(&self.unsaved_checksums).get(&id) {
            task.checksums = checksums.clone();
        }
        Ok(task)
    }

    /// 见 [`Handle::tasks`]；调用方已持着 `store` 锁。
    fn tasks_in(&self, store: &mut Store) -> Result<Vec<Task>, Error> {
        let tx = store.transaction()?;
        let mut tasks = store::list(&tx)?;
        let unsaved = lock(&self.unsaved);
        let unsaved_checksums = lock(&self.unsaved_checksums);
        for task in &mut tasks {
            if let Some(ending) = unsaved.get(&task.id) {
                ending.overlay(task);
            }
            if let Some(checksums) = unsaved_checksums.get(&task.id) {
                task.checksums = checksums.clone();
            }
        }
        Ok(tasks)
    }

    /// 见 [`Handle::actions`]；调用方持着 `store` 锁，`task` 是在锁内读的。
    fn plan(&self, task: &Task) -> crate::Plan {
        if lock(&self.discarding).contains(&task.id) {
            return crate::Plan {
                actions: Vec::new(),
                resume_after_headers: false,
            };
        }
        // 在运行的 HLS 任务按此刻的阶段：准备阶段还不知道是不是直播，照新建时的选择。停着的照新建时的选择，记下过
        // 点播总片数的不算（按直播新建、实际是点播的）
        let live = task.spec.hls().is_some_and(|hls| hls.live);
        let stage = match lock(&self.running)
            .get(&task.id)
            .map(|running| &running.control)
        {
            Some(Control::Hls(control)) => Some(control.progress().borrow().stage),
            Some(Control::HlsLive { active, .. }) => lock(active)
                .as_ref()
                .map(|control| control.progress().borrow().stage),
            _ => None,
        };
        let recording = match (&task.status, stage) {
            (Status::Running, _) if task.write_only => false,
            (Status::Running, Some(JobStage::Recording)) => true,
            (Status::Running, Some(JobStage::Preparing) | None) => live,
            (Status::Running, Some(JobStage::Downloading | JobStage::Writing | JobStage::Done)) => {
                false
            }
            _ => live && task.total.is_none(),
        };
        let offered = lock(&self.offers).contains_key(&task.id);
        let logging_in = matches!(task.status, Status::Paused | Status::Failed(_))
            && matches!(
                lock(&self.running)
                    .get(&task.id)
                    .map(|running| &running.control),
                Some(Control::Prepare(_) | Control::Replace { .. })
            );
        let plugin_installable = task
            .spec
            .web()
            .is_some_and(|web| self.plugins.can_install_for_task(&web.plugin));
        let situation = crate::Situation {
            recording,
            offered,
            logging_in,
            pages: self.pages.host().is_some(),
            plugin_installable,
            site_cookie_extension: !self.is_ephemeral(task.id)
                && self.has_site_cookie_extension()
                && matches!(task.spec.url.scheme(), "http" | "https"),
            done_target: crate::DoneTarget::Auto,
        };
        crate::plan(task, situation)
    }

    /// 提交补写了 `applied`（[`Shared::apply_unsaved`] 的返回）的事务 `tx`；提交了的补写从待补写里去掉，其间同一任务
    /// 又记了新的结束状态或校验值时留着新的。调用方持着 `store` 锁直到返回，提交与清理之间没有别的写入。
    fn commit(&self, tx: Transaction<'_>, applied: AppliedUnsaved) -> Result<(), Error> {
        tx.commit()?;
        let mut unsaved = lock(&self.unsaved);
        for (id, ending) in applied.endings {
            if unsaved.get(&id) == Some(&ending) {
                unsaved.remove(&id);
            }
        }
        drop(unsaved);
        let mut unsaved_checksums = lock(&self.unsaved_checksums);
        for (id, checksums) in applied.checksums {
            if unsaved_checksums.get(&id) == Some(&checksums) {
                unsaved_checksums.remove(&id);
            }
        }
        Ok(())
    }

    /// 停着的任务 `id`（暂停、失败或停下等用户；存储里标着运行中、准备中而已不在运行的按停着算）：在运行（含准备中）、
    /// 正在放弃、已完成、放弃没做完的
    /// 报 [`Error::Running`]、[`Error::Discarding`]、[`Error::AlreadyDone`]、[`Error::DiscardUnfinished`]，没有时报
    /// [`Error::NotFound`]。调用方持着 `store` 锁（`tx` 是它的事务），检查与之后的写入之间任务不会开始或开始放弃。
    fn stopped(&self, tx: &Transaction<'_>, id: TaskId) -> Result<Task, Error> {
        if lock(&self.running).contains_key(&id) {
            return Err(Error::Running(id));
        }
        if lock(&self.discarding).contains(&id) {
            return Err(Error::Discarding(id));
        }
        let task = store::get(tx, id)?.ok_or(Error::NotFound(id))?;
        match task.status {
            Status::Done => Err(Error::AlreadyDone(id)),
            Status::DiscardUnfinished => Err(Error::DiscardUnfinished(id)),
            Status::Preparing
            | Status::Waiting(_)
            | Status::Running
            | Status::Queued
            | Status::Paused
            | Status::Failed(_) => Ok(task),
        }
    }

    /// 存储里的任务 `id`；没有时报 [`Error::NotFound`]。
    fn get(&self, id: TaskId) -> Result<Task, Error> {
        let mut store = lock(&self.store);
        let tx = store.transaction()?;
        store::get(&tx, id)?.ok_or(Error::NotFound(id))
    }

    /// 磁力链接 `uri` 取种子信息（连 DHT 与链接里的 tracker、节点找有它的节点），返回取的进度与句柄；不查种子在不在
    /// 任务里。BT 会话建不出时直接报错；取不到时一直等，由调用方决定何时放弃。
    fn fetch_metadata(self: &Arc<Self>, uri: String) -> Result<MetadataFetch, Error> {
        let engine = self.bt_engine()?;
        let (progress, receiver) = watch::channel(MetadataProgress::default());
        let probe_dir = self.bt.probe_dir().to_path_buf();
        let slot = torrent::FetchSlot::default();
        let handle = self.runtime.spawn(torrent::fetch_metadata(
            engine,
            uri,
            probe_dir,
            progress,
            slot.clone(),
        ));
        Ok(MetadataFetch {
            progress: receiver,
            resume: MetadataHandle {
                task: AbortOnDropHandle::new(handle),
                slot,
            },
        })
    }

    /// BT 引擎；还没有时照存储里上次关闭时的端口与 DHT 状态建会话（见 [`Shared::torrent_engine`]）。不持 `store` 锁调用。
    fn bt_engine(self: &Arc<Self>) -> Result<Arc<torrent::Engine>, Error> {
        let saved = {
            let mut store = lock(&self.store);
            let tx = store.transaction()?;
            store::torrent_session(&tx)?
        };
        self.torrent_engine(saved)
    }

    /// 将拉取到的公共 tracker 结果应用到 BT 引擎：全部来源分组成功时原子更新本地缓存，
    /// 部分分组成功时不覆盖磁盘完整缓存、与内存已有列表合并去重后立即供会话使用。
    async fn apply_public_outcome(&self, outcome: PublicFetchOutcome) -> PublicTrackers {
        if outcome.complete {
            if let Some(cache_path) = self.bt.public_cache_path() {
                let to_save = outcome.trackers.clone();
                let _saved = tokio::task::spawn_blocking(move || {
                    public_trackers::save_cache(&cache_path, &to_save)
                })
                .await;
            }
            let ready = PublicTrackers::Ready(outcome.trackers.into());
            self.bt.set_public(ready.clone());
            ready
        } else {
            let mut merged = outcome.trackers;
            if let PublicTrackers::Ready(existing) = self.bt.public() {
                public_trackers::merge_dedup(&mut merged, existing.iter().cloned());
            }
            let ready = PublicTrackers::Ready(merged.into());
            self.bt.set_public(ready.clone());
            ready
        }
    }

    /// BT 引擎；还没有时照 `saved` 建会话（见 [`Bt::engine`]），第一次建时开始后台刷新公共 tracker 列表与定期保存 DHT 状态。
    fn torrent_engine(
        self: &Arc<Self>,
        saved: torrent::SessionState,
    ) -> Result<Arc<torrent::Engine>, Error> {
        let (engine, newly_picked_port) = self.bt.engine(saved)?;
        if let Some(port) = newly_picked_port {
            let weak = Arc::downgrade(self);
            self.runtime.spawn(async move {
                if let Some(shared) = weak.upgrade()
                    && shared
                        .write(|tx| store::set_torrent_port_if_unset(tx, port))
                        .is_ok()
                {
                    shared.events.send(Event::SettingsChanged);
                }
            });
        }
        if let Some(groups) = self.bt.begin_public() {
            let fetching = self.runtime.spawn(fetch_public_trackers(
                Arc::downgrade(self),
                self.engine.clone(),
                groups,
            ));
            *lock(&self.public_fetch) = Some(AbortOnDropHandle::new(fetching));
        }
        {
            let mut saving = lock(&self.dht_save);
            if saving.is_none() {
                let task = self.runtime.spawn(persist_dht_loop(Arc::downgrade(self)));
                *saving = Some(AbortOnDropHandle::new(task));
            }
        }
        self.watch_torrent_proxy();
        Ok(engine)
    }

    async fn check_network(self: &Arc<Self>) -> Result<crate::NetworkReport, Error> {
        use crate::netcheck::{self, Udp};
        let socket = |error: std::io::Error| Error::Io {
            action: crate::IoAction::Open,
            path: "UDP".into(),
            cause: error,
        };
        let engine = self.bt.existing();
        if let Some(engine) = &engine {
            engine.request_stats();
        }
        let bootstrap_hosts = {
            let configured = self.bt.dht_bootstrap();
            if configured.is_empty() {
                netcheck::resolve_dht_bootstrap(&[])
            } else {
                configured
            }
        };
        let (v4, trackers) = (
            Udp::direct(false).await.map_err(socket)?,
            Udp::direct(false).await.map_err(socket)?,
        );
        let direct = async {
            let (found, unresolved) = netcheck::bootstrap(&bootstrap_hosts, false).await;
            netcheck::dht(&v4, &found, unresolved).await
        };
        let ipv6 = async {
            if !netcheck::has_public_ipv6().await {
                return None;
            }
            Some(match Udp::direct(true).await {
                Ok(udp) => {
                    let (found, unresolved) = netcheck::bootstrap(&bootstrap_hosts, true).await;
                    let measured = netcheck::dht(&udp, &found, unresolved).await;
                    match measured.failure {
                        Some(why) => Err(why),
                        None => Ok(measured.bootstrap),
                    }
                }
                Err(error) => Err(error.to_string()),
            })
        };
        let udp_trackers = async {
            use crate::language::diagnostic;
            let mut fetch_timed_out = false;
            // 遇 Idle 时主动先拉取公共 tracker 列表（带下载代理 + BT 代理回退）再测 UDP tracker；若已在 Fetching 则短暂等待
            let state = match self.bt.public() {
                PublicTrackers::Idle => {
                    let groups = self.bt.public_sources();
                    if groups.is_empty() {
                        PublicTrackers::Off
                    } else {
                        let proxies = {
                            let mut store = lock(&self.store);
                            store
                                .transaction()
                                .and_then(|tx| store::settings(&tx))
                                .map(|s| (s.proxy, s.torrent_proxy))
                        };
                        match proxies {
                            Ok((download_proxy, bt_proxy)) => {
                                match tokio::time::timeout(
                                    NETWORK_PUBLIC_FETCH_TIMEOUT,
                                    fetch_public_once(
                                        &self.engine,
                                        &groups,
                                        &download_proxy,
                                        bt_proxy.as_ref(),
                                    ),
                                )
                                .await
                                {
                                    Ok(Ok(outcome)) => self.apply_public_outcome(outcome).await,
                                    Ok(Err(why)) => PublicTrackers::Failed(why),
                                    Err(_) => {
                                        fetch_timed_out = true;
                                        PublicTrackers::Idle
                                    }
                                }
                            }
                            Err(error) => {
                                PublicTrackers::Failed(format!("无法读取代理设置：{error}"))
                            }
                        }
                    }
                }
                PublicTrackers::Fetching => {
                    let mut rx = self.bt.subscribe_public();
                    let _ = tokio::time::timeout(
                        NETWORK_PUBLIC_FETCH_TIMEOUT,
                        rx.wait_for(|state| !matches!(state, PublicTrackers::Fetching)),
                    )
                    .await;
                    self.bt.public()
                }
                other => other,
            };
            if fetch_timed_out {
                Err(diagnostic!(
                    "拉取公共 tracker 列表超时",
                    "取得公共 tracker 清單逾時",
                    "Timed out fetching the public tracker list"
                ))
            } else {
                match state {
                    PublicTrackers::Ready(list) => netcheck::udp_trackers(&trackers, &list)
                        .await
                        .map_err(|why| diagnostic!("{why}", "{why}", "{why}")),
                    PublicTrackers::Off => Err(diagnostic!(
                        "未启用公共 tracker",
                        "未啟用公共 tracker",
                        "Public trackers are disabled"
                    )),
                    PublicTrackers::Idle => Err(diagnostic!(
                        "尚未获取公共 tracker 列表",
                        "尚未取得公共 tracker 清單",
                        "The public tracker list has not been fetched yet"
                    )),
                    PublicTrackers::Fetching => Err(diagnostic!(
                        "正在获取公共 tracker 列表",
                        "正在取得公共 tracker 清單",
                        "Fetching the public tracker list"
                    )),
                    PublicTrackers::Failed(why) => Err(diagnostic!(
                        "公共 tracker 列表获取失败（{why}）",
                        "無法取得公共 tracker 清單（{why}）",
                        "Could not fetch the public tracker list ({why})"
                    )),
                }
            }
        };
        let proxy_url = self.bt.proxy_url();
        let proxied = async {
            let url = proxy_url.as_ref()?;
            Some(netcheck::through_proxy(url, &bootstrap_hosts).await)
        };
        let cgnat = netcheck::has_cgnat_ipv4();
        let (dht, ipv6, trackers, proxied, cgnat_local) =
            tokio::join!(direct, ipv6, udp_trackers, proxied, cgnat);
        let proxy = match (proxy_url, proxied) {
            (Some(url), Some(through)) => {
                let through = through.map_err(socket)?;
                // 记进 BT 引擎（取种子信息的界面与诊断随之更新），报告照记下的出
                let check = self.bt.record_proxy_check(
                    &url,
                    netcheck::judge_proxy(&through),
                    netcheck::resolved(&through),
                );
                Some(netcheck::Proxied {
                    address: hs_m3u8_core::bare_url(&url),
                    check,
                    dht: through.ok(),
                })
            }
            _ => None,
        };
        Ok(netcheck::report(&netcheck::Measured {
            dht,
            trackers,
            ipv6,
            proxy,
            session: engine.map(|engine| engine.session_facts(cgnat_local)),
        }))
    }

    /// 照现在的 BT 代理看着它：已在看着同一个地址时不动；改了或改成直连时停下看着旧的，设了时开始看着新的。开始时探
    /// 一次（之前记下的结果可能是 BT 会话建起前量的）；之后每 [`PROXY_RECHECK`] 看一眼，还没探、探出用不了，或
    /// libtorrent 经它报过错时再探，能用时每 [`PROXY_RECHECK_USABLE`] 复查一次。探只经代理发包（见
    /// [`crate::netcheck::probe_proxy`]），探到的记下（见 [`Bt::set_proxy_check`]）。服务释放即止。
    fn watch_torrent_proxy(self: &Arc<Self>) {
        let mut watching = lock(&self.proxy_probe);
        // 在锁内读：与同时改代理的不会把新地址的看护换成旧地址的
        let url = self.bt.proxy_url();
        if let (Some((watched, _)), Some(url)) = (&*watching, &url)
            && watched == url
        {
            return;
        }
        *watching = None;
        let Some(url) = url else {
            return;
        };
        let shared = Arc::downgrade(self);
        let hosts = self.bt.dht_bootstrap();
        let watched = url.clone();
        let probing = self.runtime.spawn(async move {
            let mut ticks = tokio::time::interval(PROXY_RECHECK);
            let mut last_probe: Option<tokio::time::Instant> = None;
            loop {
                ticks.tick().await;
                let stale = last_probe.is_none_or(|at| at.elapsed() >= PROXY_RECHECK_USABLE);
                match shared.upgrade().map(|shared| shared.bt.proxy_due(&url)) {
                    Some(Some(due)) if due || stale => {}
                    Some(Some(_)) => continue,
                    // 代理改了或服务已释放
                    Some(None) | None => return,
                }
                last_probe = Some(tokio::time::Instant::now());
                let (check, fake) = crate::netcheck::probe_proxy(&url, &hosts).await;
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                shared.bt.set_proxy_check(&url, check, fake);
            }
        });
        *watching = Some((watched, AbortOnDropHandle::new(probing)));
    }

    /// 让下完的 BT 任务 `id` 做种（见 [`Handle::seed`]）：在 `store` 锁内核对、记下在做种并登记，再在运行时里加入会话；
    /// 调用方须在运行时里。
    fn start_seeding(self: &Arc<Self>, id: TaskId) -> Result<(), Error> {
        let (engine, info_hash, resume, root) = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            if lock(&self.discarding).contains(&id) {
                return Err(Error::Discarding(id));
            }
            if lock(&self.seeders).contains_key(&id) {
                return Err(Error::Seeding(id));
            }
            let tx = store.transaction()?;
            let applied = self.apply_unsaved(&tx)?;
            let task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
            let spec = match (&task.status, task.spec.torrent()) {
                (Status::Done, Some(spec)) => spec.clone(),
                _ => {
                    return Err(Error::InvalidInput(format!(
                        "{id}不是下完的 BT 任务，不能做种"
                    )));
                }
            };
            let engine = self.torrent_engine(store::torrent_session(&tx)?)?;
            let resume = store::torrent_resume(&tx, id)?;
            store::set_seeding_task(&tx, id, true)?;
            self.commit(tx, applied)?;
            self.events.send(Event::Changed {
                task: Box::new(Task {
                    seeding: true,
                    ..task
                }),
            });
            (engine, spec.info_hash, resume, spec.root)
        };
        let started = async move {
            let folder = root
                .parent()
                .expect("内容的根是以文件名结尾的绝对路径")
                .to_path_buf();
            torrent::start_seeding(engine, &info_hash, &resume, &folder).await
        };
        self.track_seeding(id, started);
        Ok(())
    }

    /// 登记任务 `id` 在做种，等 `started` 给出加进会话的种子后做种（期间每 5 分钟存一次进度），直到停下；停下时存下进度，
    /// 发出 [`Event::SeedingEnded`]。应用退出时停下的（用户没先停止做种，也不是到了条件或文件不全）记着在做种，下次打开
    /// 接着做，别的记为不再做种。调用方须在运行时里。
    fn track_seeding(
        self: &Arc<Self>,
        id: TaskId,
        started: impl Future<Output = Result<Seeder, Error>> + Send + 'static,
    ) {
        let cancel = CancellationToken::new();
        let by_user = Arc::new(AtomicBool::new(false));
        let (ended_tx, ended) = watch::channel(false);
        {
            let mut store = lock(&self.store);
            // 若在 conclude 与 track_seeding 之间的锁外窗口内该任务已被放弃或从存储中移除，不再登记幽灵做种，直接丢弃 Seeder
            let active_done_seeding = !lock(&self.discarding).contains(&id)
                && self
                    .task_in(&mut store, id)
                    .is_ok_and(|t| t.status == Status::Done && t.seeding);
            if !active_done_seeding {
                drop(store);
                self.tracker.spawn(async move {
                    if let Ok(seeder) = started.await {
                        seeder.abort().await;
                    }
                });
                return;
            }
            lock(&self.seeders).insert(
                id,
                SeedControl {
                    cancel: cancel.clone(),
                    by_user: by_user.clone(),
                    ended,
                },
            );
            // 关闭之后才登记的（下完时正赶上退出）随即停下
            if self.closed.load(Ordering::Relaxed) {
                cancel.cancel();
            }
            self.events.send(Event::SeedingStarted { id });
        }
        let shared = self.clone();
        let policy = self.seeding.subscribe();
        self.tracker.spawn(async move {
            let events = shared.events.clone();
            let seeded = match started.await {
                Ok(seeder) => {
                    let saving = shared.clone();
                    torrent::seed(
                        seeder,
                        policy,
                        cancel,
                        |progress| {
                            events.send(Event::TorrentProgress {
                                id,
                                progress: Box::new(progress),
                            });
                        },
                        |resume| {
                            let saved = resume.and_then(|resume| {
                                saving
                                    .write(|tx| store::set_torrent_resume(tx, id, &resume))
                                    .map_err(|error| error.to_string())
                            });
                            if let Err(reason) = saved {
                                saving.events.send(Event::SeedingNotSaved { id, reason });
                            }
                        },
                    )
                    .await
                }
                Err(error) => torrent::Seeded {
                    end: SeedEnd::Failed(error.to_string()),
                    resume: None,
                },
            };
            // 应用退出时停下的（停下时出了错也算），下次打开接着做
            let keep = shared.closed.load(Ordering::Relaxed)
                && !by_user.load(Ordering::Relaxed)
                && !matches!(seeded.end, SeedEnd::Reached | SeedEnd::Incomplete);
            // 写入、发事件、撤登记都在 `store` 锁内：等它停下的移除（`Handle::forget`）删记录的事件排在这之后
            let mut store = lock(&shared.store);
            let saved = shared.write_in(&mut store, |tx| {
                if let Some(resume) = &seeded.resume {
                    store::set_torrent_resume(tx, id, resume)?;
                }
                store::set_seeding_task(tx, id, keep)?;
                store::get(tx, id)?.ok_or(Error::NotFound(id))
            });
            let unsaved = match saved {
                Ok(task) => {
                    shared.events.send(Event::Changed {
                        task: Box::new(task),
                    });
                    None
                }
                Err(error) => Some(error.to_string()),
            };
            shared.events.send(Event::SeedingEnded {
                id,
                end: seeded.end,
                unsaved,
            });
            lock(&shared.seeders).remove(&id);
            ended_tx.send_replace(true);
        });
    }

    /// 见 [`Handle::stop_seeding`]；在做种时返回它停下的信号。
    pub(super) fn stop_seeding(&self, id: TaskId) -> Result<Option<watch::Receiver<bool>>, Error> {
        let mut store = lock(&self.store);
        let tx = store.transaction()?;
        let applied = self.apply_unsaved(&tx)?;
        let Some((cancel, by_user, ended)) = lock(&self.seeders).get(&id).map(|seeder| {
            (
                seeder.cancel.clone(),
                seeder.by_user.clone(),
                seeder.ended.clone(),
            )
        }) else {
            return Ok(None);
        };
        store::set_seeding_task(&tx, id, false)?;
        self.commit(tx, applied)?;
        // 提交了才停（提交失败时做种照旧，与报的错一致），仍在 `store` 锁内：与关闭的先后分明
        by_user.store(true, Ordering::Relaxed);
        cancel.cancel();
        Ok(Some(ended))
    }

    /// 为 [`Handle::delete_with_files`] 收集已完成任务的受管磁盘目标。
    fn collect_done_file_targets(&self, id: TaskId) -> Result<DoneFileTargets, Error> {
        let mut store = lock(&self.store);
        let tx = store.transaction()?;
        if lock(&self.running).contains_key(&id) {
            return Err(Error::Running(id));
        }
        if lock(&self.seeders).contains_key(&id) {
            return Err(Error::Seeding(id));
        }
        let task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
        if task.status != Status::Done {
            return Err(Error::NotFinished(id));
        }
        let mut files = Vec::new();
        let mut hls_dirs = Vec::new();
        if let Some(media) = task.result.as_ref().and_then(|r| r.media.as_deref()) {
            files.extend(media.sidecar_files.iter().cloned());
        }
        let torrent = match &task.spec.kind {
            Kind::File(spec) => {
                files.push(spec.path.clone());
                None
            }
            Kind::Web(spec) => {
                files.push(spec.path.clone());
                None
            }
            Kind::Hls(spec) => {
                match &spec.output {
                    OutputSpec::Mp4(path) | OutputSpec::Matroska(path) => files.push(path.clone()),
                    OutputSpec::Hls(dir) => hls_dirs.push(dir.clone()),
                    OutputSpec::Both { mp4, hls } => {
                        files.push(mp4.clone());
                        hls_dirs.push(hls.clone());
                    }
                }
                None
            }
            Kind::FlvLive(_) => {
                // HTTP-FLV 受管文件始终以实存分段列表为准（单段归并后 flv_segments[0].path 即主路径），绝不触碰未写入的 spec.path
                for seg in &task.flv_segments {
                    if !files.contains(&seg.path) {
                        files.push(seg.path.clone());
                    }
                }
                None
            }
            Kind::Torrent(spec) => {
                let resume = store::torrent_resume(&tx, id)?.data;
                Some((spec.info_hash.clone(), resume, spec.root.clone()))
            }
            Kind::Cloud(spec) => {
                if let Some(root) = &spec.root {
                    let cloud_files = store::cloud_files(&tx, id)?;
                    return Ok(DoneFileTargets {
                        files,
                        hls_dirs,
                        torrent: None,
                        cloud: Some((root.clone(), cloud_files)),
                    });
                }
                None
            }
            Kind::Pending(_) => return Err(Error::NotFinished(id)),
        };
        Ok(DoneFileTargets {
            files,
            hls_dirs,
            torrent,
            cloud: None,
        })
    }

    /// 见 [`Handle::forget`]：不在做种的任务。在做种的报 [`Error::Seeding`]，在运行的（含刚停下、还在收尾的）报
    /// [`Error::Running`]。删了记录在 `store` 锁内发 [`Event::Removed`]。
    fn forget(&self, id: TaskId) -> Result<(), Error> {
        self.forget_inner(id, false)
    }

    /// 通用重下前安全放弃已停止的未完成任务（`Failed`/`Paused`）：与 [`Handle::discard`] 共享同一套 `discarding` 锁与清理路径。
    pub(super) async fn discard_stopped_for_redownload(
        self: &Arc<Self>,
        id: TaskId,
    ) -> Result<(), Error> {
        self.stream.revoke_task(id);
        let guard = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            if lock(&self.running).contains_key(&id) {
                return Err(Error::Running(id));
            }
            let task = self.task_in(&mut store, id)?;
            if !matches!(task.status, Status::Failed(_) | Status::Paused) {
                return Err(Error::InvalidInput(format!("{id}状态已变化，无法重新下载")));
            }
            if !lock(&self.discarding).insert(id) {
                return Err(Error::Discarding(id));
            }
            self.events.send(Event::Discarding { id });
            DiscardGuard {
                id,
                shared: Arc::clone(self),
            }
        };
        let discarding = run_discard(id, self, None);
        let result = tokio::time::timeout(DISCARD_TIMEOUT, discarding)
            .await
            .unwrap_or_else(|_| {
                Err(Error::TimedOut {
                    action: crate::TimeoutAction::Discard(id),
                    after: DISCARD_TIMEOUT,
                })
            });
        let _store = lock(&self.store);
        drop(guard);
        self.events.send(Event::Discarded {
            id,
            result: result.as_ref().cloned().map_err(ToString::to_string),
        });
        result.map(|_| ())
    }

    /// 通用重下前移除已完成任务记录（仅删库与 `.parts`，绝不触碰磁盘上的成品文件）。
    pub(super) async fn forget_done_for_redownload(
        self: &Arc<Self>,
        id: TaskId,
    ) -> Result<(), Error> {
        self.stream.revoke_task(id);
        let _guard = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            if lock(&self.running).contains_key(&id)
                || lock(&self.appending_subtitles).contains(&id)
            {
                return Err(Error::Running(id));
            }
            let task = self.task_in(&mut store, id)?;
            if task.status != Status::Done {
                return Err(Error::InvalidInput(format!("{id}状态已变化，无法重新下载")));
            }
            if !lock(&self.discarding).insert(id) {
                return Err(Error::Discarding(id));
            }
            DiscardGuard {
                id,
                shared: Arc::clone(self),
            }
        };
        if let Some(mut ended) = self.stop_seeding(id)? {
            let _ended = ended.wait_for(|done| *done).await;
        }
        self.forget_inner(id, true)
    }

    fn forget_inner(&self, id: TaskId, allow_discarding: bool) -> Result<(), Error> {
        let mut store = lock(&self.store);
        let discarding_snapshot = lock(&self.discarding).clone();
        let (part, effects) = self.write_in(&mut store, |tx| {
            if lock(&self.running).contains_key(&id)
                || lock(&self.appending_subtitles).contains(&id)
            {
                return Err(Error::Running(id));
            }
            if !allow_discarding && lock(&self.discarding).contains(&id) {
                return Err(Error::Discarding(id));
            }
            if lock(&self.seeders).contains_key(&id) {
                return Err(Error::Seeding(id));
            }
            let task = store::get(tx, id)?.ok_or(Error::NotFound(id))?;
            let unfinished = task.work_dir.is_some()
                || task.spec.torrent().is_some()
                || task.spec.pending().is_some();
            if task.status != Status::Done && unfinished {
                return Err(Error::NotFinished(id));
            }
            // BT：没选的文件与选了的共用的块里没选的部分存在保存目录里的 .parts（做种时要读），不归用户；记录删了之后在
            // 后台删
            let part = match task.spec.torrent() {
                Some(spec) => Some((torrent_folder(spec), store::torrent_resume(tx, id)?.data)),
                None => None,
            };
            let effects =
                self.delete_task_with_batch_cleanup_in_tx(tx, id, &discarding_snapshot)?;
            Ok((part, effects))
        })?;
        if let Some((_, cancel)) = lock(&self.checksums).remove(&id) {
            cancel.cancel();
        }
        self.emit_task_deleted(id, effects);
        drop(store);
        if let Some((folder, resume)) = part {
            self.forget_part_file(folder, resume);
        }
        Ok(())
    }

    /// 在运行时的阻塞线程上删掉移除了的 BT 任务在保存目录 `folder` 里的 `.parts`（名字由续传数据 `resume` 得出）；删不掉
    /// 或读不出名字时发 [`Event::Orphaned`]。调用方须在运行时里。
    fn forget_part_file(&self, folder: PathBuf, resume: Vec<u8>) {
        let events = self.events.clone();
        self.tracker.spawn(async move {
            let removed = tokio::task::spawn_blocking(move || {
                let name = TorrentInfo::of(&resume)
                    .map_err(|error| (folder.clone(), format!("读不出 .parts 的名字：{error}")))?
                    .part_file;
                let part = folder.join(name);
                match std::fs::remove_file(&part) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err((part, format!("删不掉：{error}"))),
                }
            })
            .await
            .expect("删文件不会 panic，运行时关闭时本任务也一起丢弃");
            if let Err((path, reason)) = removed {
                events.send(Event::Orphaned {
                    paths: vec![path],
                    reason,
                });
            }
        });
    }

    /// 把待补写的结束状态与校验值写进事务 `tx`，返回写了的；任务已不在存储里的不写（它被放弃或移除了）。
    fn apply_unsaved(&self, tx: &Transaction<'_>) -> Result<AppliedUnsaved, Error> {
        let endings: Vec<(TaskId, Ending)> = lock(&self.unsaved)
            .iter()
            .map(|(id, ending)| (*id, ending.clone()))
            .collect();
        for (id, ending) in &endings {
            match save_ending(tx, *id, ending) {
                Ok(()) | Err(Error::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
        let checksums: Vec<(TaskId, crate::Checksums)> = lock(&self.unsaved_checksums)
            .iter()
            .map(|(id, cs)| (*id, cs.clone()))
            .collect();
        for (id, cs) in &checksums {
            match store::set_checksums(tx, *id, cs) {
                Ok(()) | Err(Error::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(AppliedUnsaved { endings, checksums })
    }

    /// 按 `draft` 定下任务的规格，交给 `commit` 记进存储并开始（或进入排队）。
    /// 支持重名询问（返回 [`EstablishOutcome::Duplicate`]）、自动编号记录原名、覆盖已有磁盘文件与自动创建分目录子目录。
    async fn establish(
        self: &Arc<Self>,
        draft: Draft,
        batch_rule: Option<&crate::BatchTaskRule>,
        commit: impl Fn(Established<'_>) -> Result<Task, Error>,
    ) -> Result<EstablishOutcome, Error> {
        // 与换请求头时同样校验：网页视频的 Cookie 交给插件子进程，不经核心
        for (name, value) in &draft.headers {
            check_option_header(name, value).map_err(Error::InvalidInput)?;
        }
        let folder = output::normalized_folder(&draft)?;
        let info = match &draft.kind {
            DraftKind::Torrent { resume, wanted } => {
                // 解析整个续传数据（大种子有几 MB），在阻塞线程上做
                let (headers, resume, wanted) =
                    (draft.headers.is_empty(), resume.clone(), wanted.clone());
                let info =
                    tokio::task::spawn_blocking(move || torrent_draft(headers, &resume, &wanted))
                        .await
                        .expect("读种子信息不会 panic，运行时关闭时本任务也一起丢弃")?;
                Some(info)
            }
            DraftKind::Hls { .. } | DraftKind::FlvLive { .. } | DraftKind::File { .. } => None,
            DraftKind::Web(_) => {
                web_task::check_headers(&draft.headers)?;
                None
            }
            DraftKind::Cloud {
                provider,
                plugin,
                user,
            } => {
                let mut spec = self.cloud_spec(
                    draft.url,
                    folder,
                    *provider,
                    plugin.clone(),
                    user.clone(),
                    !draft.headers.is_empty(),
                )?;
                spec.source_page = draft.source_page.clone();
                spec.source_browser = draft.source_browser;
                return commit(Established {
                    spec: &spec,
                    work_dir: None,
                    resume: None,
                    overwrite: false,
                    renamed_from: None,
                    plugin_account: draft.plugin_account.as_deref(),
                })
                .map(|_| EstablishOutcome::Settled);
            }
        };
        let base = output::draft_base(&draft, info.as_ref(), batch_rule)?;
        let preference = match &draft.kind {
            DraftKind::Hls { preference, .. } => Some(StoredPreference::try_from(preference)?),
            DraftKind::FlvLive { .. }
            | DraftKind::File { .. }
            | DraftKind::Torrent { .. }
            | DraftKind::Cloud { .. }
            | DraftKind::Web(_) => None,
        };
        loop {
            let (taken, taken_active, on_duplicate) = {
                let mut store = lock(&self.store);
                let tx = store.transaction()?;
                (
                    store::taken_paths(&tx)?,
                    store::taken_active_paths(&tx)?,
                    store::settings(&tx)?.on_duplicate,
                )
            };
            let seen = if draft.overwrite {
                taken_active.clone()
            } else {
                taken.clone()
            };
            let ask_duplicate = !draft.overwrite
                && !draft.auto_number
                && (draft.ask_duplicate || on_duplicate == crate::DuplicatePolicy::Ask);
            let (folder, base) = (folder.clone(), base.clone());
            let (title, work_dir, resume, kind, renamed_from) = match &draft.kind {
                DraftKind::Hls {
                    output,
                    subtitles,
                    live,
                    audio_only,
                    clip,
                    live_options,
                    ..
                } => {
                    let (output_kind, subtitles, audio_only, clip, live_options) =
                        (*output, *subtitles, *audio_only, *clip, *live_options);
                    if audio_only && !matches!(output_kind, OutputKind::Mp4 | OutputKind::Matroska)
                    {
                        return Err(Error::InvalidInput("仅音频任务不能输出本地 HLS".to_owned()));
                    }
                    let ext = match (output_kind, audio_only) {
                        (OutputKind::Matroska, true) => "mka",
                        (OutputKind::Matroska, false) => "mkv",
                        (_, true) => "m4a",
                        (_, false) => "mp4",
                    };
                    let orig_names = naming::hls_names(&base);
                    if draft.overwrite {
                        let folder_c = folder.clone();
                        let names_c = orig_names.clone();
                        let active_c = taken_active.clone();
                        let conflict = named(&draft.folder, move || {
                            Ok(names_c
                                .into_iter()
                                .find(|n| {
                                    active_c.contains(&naming::path_key(
                                        &folder_c.join(n).to_string_lossy(),
                                    ))
                                })
                                .map(|n| folder_c.join(n)))
                        })
                        .await?;
                        if let Some(path) = conflict {
                            return Err(Error::PathTaken(path));
                        }
                        let merged = folder.join(format!("{base}.{ext}"));
                        let hls = folder.join(&base);
                        let output_spec = match output_kind {
                            crate::OutputKind::Mp4 => OutputSpec::Mp4(merged),
                            crate::OutputKind::Matroska => OutputSpec::Matroska(merged),
                            crate::OutputKind::Hls => OutputSpec::Hls(hls),
                            crate::OutputKind::Both => OutputSpec::Both { mp4: merged, hls },
                        };
                        let work_dir = output_spec.options().resolved_work_dir()?;
                        let preference = preference.clone().expect("HLS 的草稿上面已转好选轨偏好");
                        let kind = Kind::Hls(HlsSpec {
                            preference,
                            output: output_spec,
                            subtitles,
                            live: *live,
                            audio_only,
                            clip,
                            live_options,
                        });
                        (base.clone(), Some(work_dir), None, kind, None)
                    } else {
                        let orig_display = match output_kind {
                            crate::OutputKind::Mp4
                            | crate::OutputKind::Matroska
                            | crate::OutputKind::Both => {
                                format!("{base}.{ext}")
                            }
                            crate::OutputKind::Hls => base.clone(),
                        };
                        let mut targets = vec![orig_display.clone()];
                        if output_kind == OutputKind::Both {
                            targets.push(base.clone());
                        }
                        let folder_c = folder.clone();
                        let base_c = base.clone();
                        let taken_c = taken.clone();
                        let active_c = taken_active.clone();
                        let ((title, output_spec), can_overwrite) =
                            named(&draft.folder, move || {
                                let res = naming::output_for(
                                    &folder_c,
                                    &base_c,
                                    output_kind,
                                    audio_only,
                                    &taken_c,
                                )?;
                                // 仅关联名称被占用时也要询问，但没有可被本次输出替换的目标。
                                let can_ow = ask_duplicate
                                    && res.0 != base_c
                                    && orig_names.iter().all(|n| {
                                        !active_c.contains(&naming::path_key(
                                            &folder_c.join(n).to_string_lossy(),
                                        ))
                                    })
                                    && naming::any_occupied(&folder_c, &targets, &HashSet::new())?;
                                Ok((res, can_ow))
                            })
                            .await?;
                        if ask_duplicate && title != base {
                            let suggested = match output_kind {
                                crate::OutputKind::Mp4
                                | crate::OutputKind::Matroska
                                | crate::OutputKind::Both => {
                                    format!("{title}.{ext}")
                                }
                                crate::OutputKind::Hls => title,
                            };
                            return Ok(EstablishOutcome::Duplicate(DuplicateOffer {
                                folder,
                                name: orig_display,
                                suggested,
                                can_overwrite,
                            }));
                        }
                        let renamed = (title != base).then_some(orig_display);
                        let work_dir = output_spec.options().resolved_work_dir()?;
                        let preference = preference.clone().expect("HLS 的草稿上面已转好选轨偏好");
                        let kind = Kind::Hls(HlsSpec {
                            preference,
                            output: output_spec,
                            subtitles,
                            live: *live,
                            audio_only,
                            clip,
                            live_options,
                        });
                        (title, Some(work_dir), None, kind, renamed)
                    }
                }
                DraftKind::FlvLive {
                    container,
                    max_duration_secs,
                    ..
                } => {
                    let (container, max_duration_secs) = (*container, *max_duration_secs);
                    let output_kind = match container {
                        crate::FlvLiveContainer::Mp4 => OutputKind::Mp4,
                        crate::FlvLiveContainer::Matroska => OutputKind::Matroska,
                    };
                    let ext = container.ext();
                    let orig_names = naming::hls_names(&base);
                    if draft.overwrite {
                        let folder_c = folder.clone();
                        let names_c = orig_names.clone();
                        let active_c = taken_active.clone();
                        let conflict = named(&draft.folder, move || {
                            Ok(names_c
                                .into_iter()
                                .find(|n| {
                                    active_c.contains(&naming::path_key(
                                        &folder_c.join(n).to_string_lossy(),
                                    ))
                                })
                                .map(|n| folder_c.join(n)))
                        })
                        .await?;
                        if let Some(path) = conflict {
                            return Err(Error::PathTaken(path));
                        }
                        let merged = folder.join(format!("{base}.{ext}"));
                        let output_spec = match container {
                            crate::FlvLiveContainer::Mp4 => OutputSpec::Mp4(merged.clone()),
                            crate::FlvLiveContainer::Matroska => {
                                OutputSpec::Matroska(merged.clone())
                            }
                        };
                        let work_dir = output_spec.options().resolved_work_dir()?;
                        let kind = Kind::FlvLive(crate::FlvLiveSpec {
                            path: merged,
                            container,
                            max_duration_secs,
                        });
                        (base.clone(), Some(work_dir), None, kind, None)
                    } else {
                        let orig_display = format!("{base}.{ext}");
                        let targets = vec![orig_display.clone()];
                        let folder_c = folder.clone();
                        let base_c = base.clone();
                        let taken_c = taken.clone();
                        let active_c = taken_active.clone();
                        let ((title, output_spec), can_overwrite) =
                            named(&draft.folder, move || {
                                let res = naming::output_for(
                                    &folder_c,
                                    &base_c,
                                    output_kind,
                                    false,
                                    &taken_c,
                                )?;
                                let can_ow = ask_duplicate
                                    && res.0 != base_c
                                    && orig_names.iter().all(|n| {
                                        !active_c.contains(&naming::path_key(
                                            &folder_c.join(n).to_string_lossy(),
                                        ))
                                    })
                                    && naming::any_occupied(&folder_c, &targets, &HashSet::new())?;
                                Ok((res, can_ow))
                            })
                            .await?;
                        if ask_duplicate && title != base {
                            let suggested = format!("{title}.{ext}");
                            return Ok(EstablishOutcome::Duplicate(DuplicateOffer {
                                folder,
                                name: orig_display,
                                suggested,
                                can_overwrite,
                            }));
                        }
                        let renamed = (title != base).then_some(orig_display);
                        let work_dir = output_spec.options().resolved_work_dir()?;
                        let path = match output_spec {
                            OutputSpec::Mp4(p) | OutputSpec::Matroska(p) => p,
                            _ => unreachable!("HTTP-FLV 仅支持 MP4 或 MKV 输出"),
                        };
                        let kind = Kind::FlvLive(crate::FlvLiveSpec {
                            path,
                            container,
                            max_duration_secs,
                        });
                        (title, Some(work_dir), None, kind, renamed)
                    }
                }
                DraftKind::File {
                    expected,
                    chunk_size,
                    ..
                } => {
                    let orig_work = naming::file_work_dir(&folder.join(&base))
                        .file_name()
                        .expect("任务目录以文件名结尾")
                        .to_string_lossy()
                        .into_owned();
                    let orig_names = vec![base.clone(), orig_work];
                    if draft.overwrite {
                        let folder_c = folder.clone();
                        let names_c = orig_names.clone();
                        let active_c = taken_active.clone();
                        let conflict = named(&draft.folder, move || {
                            Ok(names_c
                                .into_iter()
                                .find(|n| {
                                    active_c.contains(&naming::path_key(
                                        &folder_c.join(n).to_string_lossy(),
                                    ))
                                })
                                .map(|n| folder_c.join(n)))
                        })
                        .await?;
                        if let Some(path) = conflict {
                            return Err(Error::PathTaken(path));
                        }
                        let path = folder.join(&base);
                        let work_dir = naming::file_work_dir(&path);
                        let kind = Kind::File(FileSpec {
                            path,
                            expected: expected.clone(),
                            chunk_size: *chunk_size,
                        });
                        (base.clone(), Some(work_dir), None, kind, None)
                    } else {
                        let folder_c = folder.clone();
                        let base_c = base.clone();
                        let names_c = orig_names.clone();
                        let taken_c = taken.clone();
                        let active_c = taken_active.clone();
                        let (occupied, (name, path), can_overwrite) =
                            named(&draft.folder, move || {
                                let occ = naming::any_occupied(&folder_c, &names_c, &taken_c)?;
                                let can_ow = names_c.iter().all(|n| {
                                    !active_c.contains(&naming::path_key(
                                        &folder_c.join(n).to_string_lossy(),
                                    ))
                                });
                                let res = naming::file_output_for(&folder_c, &base_c, &taken_c)?;
                                Ok((occ, res, can_ow))
                            })
                            .await?;
                        if ask_duplicate && occupied {
                            return Ok(EstablishOutcome::Duplicate(DuplicateOffer {
                                folder,
                                name: base,
                                suggested: name,
                                can_overwrite,
                            }));
                        }
                        let renamed = (name != base).then_some(base);
                        let work_dir = naming::file_work_dir(&path);
                        let kind = Kind::File(FileSpec {
                            path,
                            expected: expected.clone(),
                            chunk_size: *chunk_size,
                        });
                        (name, Some(work_dir), None, kind, renamed)
                    }
                }
                DraftKind::Torrent { resume, wanted } => {
                    let info = info.as_ref().expect("BT 的草稿上面已读出种子信息");
                    let (single, info_hash) = (info.single_file(), info.info_hash.clone());
                    let fallback = info_hash.clone();
                    let orig_names = vec![base.clone()];
                    let (root_name, root, renamed) = if draft.overwrite {
                        return Err(Error::InvalidInput(
                            "BT 任务不支持覆盖已有文件或目录，请另存或改名".to_owned(),
                        ));
                    } else {
                        let folder_c = folder.clone();
                        let base_c = base.clone();
                        let names_c = orig_names.clone();
                        let taken_c = taken.clone();
                        let fallback_c = fallback.clone();
                        let (occupied, (root_name, root)) = named(&draft.folder, move || {
                            let occ = naming::any_occupied(&folder_c, &names_c, &taken_c)?;
                            let res = naming::torrent_root_for(
                                &folder_c,
                                &base_c,
                                single,
                                &fallback_c,
                                &taken_c,
                            )?;
                            Ok((occ, res))
                        })
                        .await?;
                        if ask_duplicate && occupied {
                            return Ok(EstablishOutcome::Duplicate(DuplicateOffer {
                                folder,
                                name: base,
                                suggested: root_name,
                                can_overwrite: false,
                            }));
                        }
                        let renamed = (root_name != base).then_some(base);
                        (root_name, root, renamed)
                    };
                    let (resume, root_named, wanted) =
                        (resume.clone(), root_name.clone(), wanted.clone());
                    let placed = tokio::task::spawn_blocking(move || {
                        torrent::place(&resume, &root_named, &wanted)
                    })
                    .await
                    .expect("改根名不会 panic，运行时关闭时本任务也一起丢弃")?;
                    let kind = Kind::Torrent(TorrentSpec {
                        info_hash,
                        root,
                        sequential: false,
                        prioritize_first_last: false,
                    });
                    (root_name, None, Some(placed), kind, renamed)
                }
                DraftKind::Cloud { .. } => unreachable!("云离线的草稿上面已交给 create_cloud"),
                DraftKind::Web(web) => {
                    let orig_work = naming::file_work_dir(&folder.join(&base))
                        .file_name()
                        .expect("任务目录以文件名结尾")
                        .to_string_lossy()
                        .into_owned();
                    let orig_names = vec![base.clone(), orig_work];
                    if draft.overwrite {
                        let folder_c = folder.clone();
                        let names_c = orig_names.clone();
                        let active_c = taken_active.clone();
                        let conflict = named(&draft.folder, move || {
                            Ok(names_c
                                .into_iter()
                                .find(|n| {
                                    active_c.contains(&naming::path_key(
                                        &folder_c.join(n).to_string_lossy(),
                                    ))
                                })
                                .map(|n| folder_c.join(n)))
                        })
                        .await?;
                        if let Some(path) = conflict {
                            return Err(Error::PathTaken(path));
                        }
                        let path = folder.join(&base);
                        let work_dir = naming::file_work_dir(&path);
                        let kind = Kind::Web(WebSpec {
                            extractor: web.extractor.clone(),
                            video_id: web.video_id.clone(),
                            video: web.video.clone(),
                            audio: web.audio.clone(),
                            container: web.container,
                            path,
                            plugin: web.plugin.clone(),
                            subtitles: web.subtitles.clone(),
                            subtitle_delivery: web.subtitle_delivery,
                        });
                        (base.clone(), Some(work_dir), None, kind, None)
                    } else {
                        let folder_c = folder.clone();
                        let base_c = base.clone();
                        let names_c = orig_names.clone();
                        let taken_c = taken.clone();
                        let active_c = taken_active.clone();
                        let (occupied, (name, path), can_overwrite) =
                            named(&draft.folder, move || {
                                let occ = naming::any_occupied(&folder_c, &names_c, &taken_c)?;
                                let can_ow = names_c.iter().all(|n| {
                                    !active_c.contains(&naming::path_key(
                                        &folder_c.join(n).to_string_lossy(),
                                    ))
                                });
                                let res = naming::file_output_for(&folder_c, &base_c, &taken_c)?;
                                Ok((occ, res, can_ow))
                            })
                            .await?;
                        if ask_duplicate && occupied {
                            return Ok(EstablishOutcome::Duplicate(DuplicateOffer {
                                folder,
                                name: base,
                                suggested: name,
                                can_overwrite,
                            }));
                        }
                        let renamed = (name != base).then_some(base);
                        let work_dir = naming::file_work_dir(&path);
                        let kind = Kind::Web(WebSpec {
                            extractor: web.extractor.clone(),
                            video_id: web.video_id.clone(),
                            video: web.video.clone(),
                            audio: web.audio.clone(),
                            container: web.container,
                            path,
                            plugin: web.plugin.clone(),
                            subtitles: web.subtitles.clone(),
                            subtitle_delivery: web.subtitle_delivery,
                        });
                        (name, Some(work_dir), None, kind, renamed)
                    }
                }
            };
            // 按类型分目录的子目录可能尚未创建：定下前确保存在
            if let Err(cause) = tokio::fs::create_dir_all(&folder).await {
                return Err(Error::Io {
                    action: crate::IoAction::Create,
                    path: folder,
                    cause,
                });
            }
            let spec = TaskSpec {
                title,
                url: draft.url.clone(),
                headers: draft.headers.clone(),
                source_page: draft.source_page.clone(),
                source_browser: draft.source_browser,
                kind,
            };
            match commit(Established {
                spec: &spec,
                work_dir,
                resume,
                overwrite: draft.overwrite,
                renamed_from: renamed_from.as_deref(),
                plugin_account: draft.plugin_account.as_deref(),
            }) {
                Err(Error::PathTaken(path))
                    if !seen.contains(&naming::path_key(&path.to_string_lossy())) => {}
                result => return result.map(|_| EstablishOutcome::Settled),
            }
        }
    }

    /// 云离线任务的规格：把 `magnet:` / `ed2k://` / `.torrent` 交给已就绪的 `provides.cloud` 插件。
    fn cloud_spec(
        self: &Arc<Self>,
        url: Url,
        folder: PathBuf,
        provider: crate::CloudProvider,
        plugin: Option<String>,
        user: String,
        has_headers: bool,
    ) -> Result<TaskSpec, Error> {
        if has_headers {
            return Err(Error::InvalidInput("云离线任务没有请求头".to_owned()));
        }
        if !matches!(url.scheme(), "magnet" | "ed2k" | "file") {
            return Err(Error::InvalidInput(
                "云离线仅支持 magnet、ed2k 链接或 .torrent 种子".to_owned(),
            ));
        }
        let spec = CloudSpec {
            provider,
            plugin,
            user,
            job: None,
            before: None,
            folder,
            root: None,
        };
        Ok(cloud::draft_spec(spec, url))
    }

    /// 设置（[`Handle::settings`] 的服务内用法）。
    fn settings(&self) -> Result<Settings, Error> {
        let mut store = lock(&self.store);
        let tx = store.transaction()?;
        store::settings(&tx)
    }

    /// 照任务 `task` 备好下载或录制，任务代理优先于全局设置，BT 使用独立会话。设置与 BT 任务的续传数据从 `tx` 读；调用方须在
    /// 运行时里。
    fn launch(
        self: &Arc<Self>,
        tx: &Transaction<'_>,
        task: &Task,
        install_first: bool,
        private: Option<&[(String, String)]>,
    ) -> Result<Launched, Error> {
        let proxy = || store::settings(tx).map(|s| task.proxy.effective(s.proxy));
        let headers = || {
            private.map_or_else(
                || self.effective_headers(task.id, &task.spec.url, &task.spec.headers),
                |secret| crate::browser::merge_ephemeral_headers(&task.spec.headers, secret),
            )
        };
        Ok(match &task.spec.kind {
            Kind::Pending(_) => unreachable!("还没定下的任务不下载：继续时重新准备"),
            Kind::Hls(_) => {
                let hdrs = headers();
                let mut req = request(task, proxy()?, &hdrs, self.max_requests)?;
                self.apply_task_cookies(task.id, &mut req.source);
                Launched::Hls(self.engine.start(req)?)
            }
            Kind::FlvLive(flv) => {
                Launched::FlvLive(self.launch_flv_live(task, flv, proxy()?, headers())?)
            }
            Kind::File(file) => {
                let hdrs = headers();
                Launched::File(self.launch_file(task, file, proxy()?, &hdrs)?)
            }
            Kind::Torrent(spec) => {
                Launched::Torrent(self.launch_torrent(tx, task.id, spec, task.speed_limit)?)
            }
            Kind::Cloud(_) => {
                let proxy = store::settings(tx)?.proxy;
                Launched::Cloud(self.launch_cloud(tx, task, proxy)?)
            }
            Kind::Web(_) => Launched::Web(self.launch_web(task, proxy()?, install_first)),
        })
    }

    /// 备好文件任务 `task`：先在独立任务协程内执行防 HTML 登录页/错误页伪装预检，通过后再启动核心分段引擎。
    fn launch_file(
        self: &Arc<Self>,
        task: &Task,
        file: &FileSpec,
        proxy: Proxy,
        headers: &[(String, String)],
    ) -> Result<FileRun, Error> {
        let mut request = file_request(task, file, proxy, headers)?;
        let scoped_cookies = self.apply_task_cookies(task.id, &mut request.source);
        let work_dir = task.work_dir.clone().ok_or(Error::NoWorkDir(task.id))?;
        let expect_non_html =
            !crate::file::is_html_expected(&file.path, file.expected.content_type.as_deref());
        let expected_etag = file.expected.etag.clone();
        let has_expected_checksum = task
            .expected_checksum
            .as_deref()
            .and_then(crate::checksum::parse_expected)
            .is_some();
        let ticket = lock(&self.verified_file_resumes).remove(&(task.id, work_dir.clone()));
        let cancel = CancellationToken::new();
        let (speed_tx, mut speed_rx) = watch::channel(task.speed_limit);
        let id = task.id;
        let engine = self.engine.clone();
        let events = self.events.clone();
        let speed = self.speed.clone();
        let work = Box::pin({
            let cancel = cancel.clone();
            async move {
                let source_for_recheck = request.source.clone();
                let (job, verified_tier) = crate::file::preflight_and_start_file(
                    &engine,
                    request,
                    &work_dir,
                    crate::file::PreflightOptions {
                        expect_non_html,
                        verify_ctx: crate::file::VerifyContext {
                            expected_etag: expected_etag.as_deref(),
                            has_expected_checksum,
                            strict_full: false,
                        },
                        ticket: ticket.as_ref(),
                        scoped_cookies: scoped_cookies.as_deref(),
                    },
                    || speed.enter_relay(),
                    &speed_rx,
                    &cancel,
                )
                .await?;
                if verified_tier == Some(crate::file::VerifyTier::SampledWeak) {
                    events.send(Event::WeakResumeVerified { id });
                }
                let control = job.control();
                control.set_speed_limit(*speed_rx.borrow_and_update());
                let done = CancellationToken::new();
                let mut last_received = 0u64;
                let forwarding = tokio::spawn(throttled(
                    control.progress(),
                    done.clone(),
                    move |progress| {
                        let delta = progress.received.saturating_sub(last_received);
                        last_received = progress.received;
                        speed.record_core_bytes(delta);
                        events.send(Event::FileProgress {
                            id,
                            progress: Box::new(progress),
                        });
                    },
                ));
                let waiting = job.wait();
                tokio::pin!(waiting);
                let result = loop {
                    tokio::select! {
                        res = &mut waiting => break res,
                        Ok(()) = speed_rx.changed() => {
                            control.set_speed_limit(*speed_rx.borrow_and_update());
                        }
                        () = cancel.cancelled() => {
                            control.cancel();
                            break waiting.await;
                        }
                    }
                };
                done.cancel();
                forwarding
                    .await
                    .expect("转发进度的任务不会 panic，运行时关闭时本任务也一起丢弃");
                match result {
                    Ok(output) => Ok(output),
                    Err(err) => Err(replace::reclassify_expired_file_change(
                        &engine,
                        source_for_recheck,
                        scoped_cookies.as_deref(),
                        expect_non_html,
                        &cancel,
                        err,
                    )
                    .await),
                }
            }
        });
        Ok(FileRun {
            cancel,
            speed_limit: speed_tx,
            work,
        })
    }

    /// 备好 BT 任务 `id`：BT 会话还没有时照 `tx` 里存的端口与 DHT 状态建，续传数据从 `tx` 读；调用方须在运行时里。
    fn launch_torrent(
        self: &Arc<Self>,
        tx: &Transaction<'_>,
        id: TaskId,
        spec: &TorrentSpec,
        initial_limit: Option<NonZeroU64>,
    ) -> Result<TorrentRun, Error> {
        let engine = self.torrent_engine(store::torrent_session(tx)?)?;
        let resume = store::torrent_resume(tx, id)?;
        let cancel = CancellationToken::new();
        let (speed_tx, speed_rx) = watch::channel(initial_limit);
        let save_resume = Arc::new(tokio::sync::Notify::new());
        let events = self.events.clone();
        let speed = self.speed.clone();
        let shared = self.clone();
        let (info_hash, folder) = (spec.info_hash.clone(), torrent_folder(spec));
        let (sequential, prioritize_first_last) = (spec.sequential, spec.prioritize_first_last);
        let seeding = self.seeding.subscribe();
        let mut slot_tracker = TorrentSlotTracker::new(TORRENT_STALL_YIELD_AFTER);
        let work = Box::pin({
            let cancel = cancel.clone();
            let save_resume = save_resume.clone();
            async move {
                let saving = shared.clone();
                let ended = torrent::run(
                    engine,
                    &info_hash,
                    resume,
                    folder,
                    torrent::RunControls {
                        seeding,
                        speed_limit: speed_rx,
                        cancel,
                        sequential,
                        prioritize_first_last,
                        save_resume,
                    },
                    |progress| {
                        speed.set_bt_rate(id, progress.download_rate);
                        let occupies = lock(&shared.running)
                            .get(&id)
                            .is_some_and(|r| r.occupies_slot);
                        match slot_tracker.update(&progress, occupies, Instant::now()) {
                            TorrentSlotAction::None => {}
                            TorrentSlotAction::Yield => {
                                shared.yield_torrent_slot(id);
                            }
                            TorrentSlotAction::Reclaim => {
                                shared.reclaim_torrent_slot(id);
                            }
                        }
                        events.send(Event::TorrentProgress {
                            id,
                            progress: Box::new(progress),
                        });
                    },
                    move |resume| {
                        let mut store = lock(&saving.store);
                        let _ = saving
                            .write_in(&mut store, |tx| store::set_torrent_resume(tx, id, &resume));
                    },
                )
                .await;
                speed.clear_bt_rate(id);
                ended
            }
        });
        Ok(TorrentRun {
            cancel,
            speed_limit: speed_tx,
            save_resume,
            work,
        })
    }

    /// 当前占用「同时下载数」并发名额的运行中任务个数（调用方持 `store` 锁）。
    fn active_slots(&self) -> usize {
        lock(&self.running)
            .values()
            .filter(|running| running.occupies_slot)
            .count()
    }

    /// 停滞或进入做种的 BT 任务主动让出并发槽位，保留其后台低占运行并立即唤醒排队中的其他任务。
    fn yield_torrent_slot(self: &Arc<Self>, id: TaskId) {
        let yielded = {
            let mut running = lock(&self.running);
            if let Some(entry) = running.get_mut(&id)
                && entry.occupies_slot
            {
                entry.occupies_slot = false;
                true
            } else {
                false
            }
        };
        if yielded {
            let shared = self.clone();
            self.tracker.spawn(async move {
                shared.drain_queue();
            });
        }
    }

    /// 后台让槽中的 BT 任务恢复有效传输后，若当前仍有空闲并发槽位则平滑重新纳管。
    fn reclaim_torrent_slot(&self, id: TaskId) {
        let mut store = lock(&self.store);
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        let max = match store.transaction().and_then(|tx| store::settings(&tx)) {
            Ok(settings) => usize::from(effective_limits(&settings).max_concurrent),
            Err(_) => return,
        };
        let mut running = lock(&self.running);
        let active = running.values().filter(|r| r.occupies_slot).count();
        if active < max
            && let Some(entry) = running.get_mut(&id)
            && !entry.occupies_slot
        {
            entry.occupies_slot = true;
        }
    }

    /// 云离线任务结束网盘轮询、进入本地取回前申请一个「同时下载数」并发名额。
    /// 返回 `Ok(true)` 表示已就地获得名额可继续取回；`Ok(false)` 表示名额已满应转入排队。
    pub(super) fn acquire_cloud_fetch_slot(&self, id: TaskId) -> Result<bool, Error> {
        let mut store = lock(&self.store);
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let tx = store.transaction()?;
        let max = usize::from(effective_limits(&store::settings(&tx)?).max_concurrent);
        drop(tx);
        let mut running = lock(&self.running);
        let Some(entry) = running.get(&id) else {
            return Ok(false);
        };
        if entry.occupies_slot {
            return Ok(true);
        }
        let active = running.values().filter(|r| r.occupies_slot).count();
        if active >= max {
            return Ok(false);
        }
        if let Some(entry) = running.get_mut(&id) {
            entry.occupies_slot = true;
        }
        Ok(true)
    }

    /// 检查并发名额并按队列顺序唤醒排队中的任务。
    fn drain_queue(self: &Arc<Self>) {
        let _entered = self.runtime.enter();
        let mut tried = HashSet::new();
        loop {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return;
            }
            let max = match store.transaction().and_then(|tx| store::settings(&tx)) {
                Ok(settings) => usize::from(effective_limits(&settings).max_concurrent),
                Err(_) => return,
            };
            if self.active_slots() >= max {
                return;
            }
            let next_id = match store.transaction().and_then(|tx| store::queued_ids(&tx)) {
                Ok(ids) => ids.into_iter().find(|id| !tried.contains(id)),
                Err(_) => return,
            };
            let Some(id) = next_id else {
                return;
            };
            tried.insert(id);
            if let Err(error) = self.resume_in(&mut store, id, Run::Resume, false) {
                match error {
                    Error::Closed | Error::Store(_) => return,
                    Error::Running(_) | Error::Discarding(_) => continue,
                    other => {
                        // 启动失败的任务标记为失败，避免卡死整条队列；写库失败时立即中止本轮避免死循环
                        let failure = match &other {
                            Error::Core(core) => Failure::of(core),
                            Error::NotLoggedIn => Failure {
                                kind: crate::FailureKind::CloudLogin,
                                message: other.to_string(),
                                detail: None,
                            },
                            Error::NoWorkDir(_) => Failure {
                                kind: crate::FailureKind::Unrecoverable,
                                message: other.to_string(),
                                detail: None,
                            },
                            _ => Failure {
                                kind: crate::FailureKind::Other,
                                message: other.to_string(),
                                detail: None,
                            },
                        };
                        let ending = Ending::of(Status::Failed(failure));
                        let saved = self.save_in(&mut store, id, &ending);
                        let write_failed = saved.is_err();
                        self.announce_in(&mut store, id, ending, None, Vec::new(), saved);
                        if write_failed {
                            return;
                        }
                    }
                }
            }
        }
    }

    /// 让停着的任务 `id` 再运行一次（或进入排队）；`bypass_queue` 为真时绕过并发上限立即开始。
    fn resume(self: &Arc<Self>, id: TaskId, run: Run, bypass_queue: bool) -> Result<Task, Error> {
        let mut store = lock(&self.store);
        self.resume_in(&mut store, id, run, bypass_queue)
    }

    /// 同 [`Shared::resume`]；调用方持着 `store` 锁、在运行时里。
    fn resume_in(
        self: &Arc<Self>,
        store: &mut Store,
        id: TaskId,
        run: Run,
        bypass_queue: bool,
    ) -> Result<Task, Error> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let tx = store.transaction()?;
        let applied = self.apply_unsaved(&tx)?;
        let mut task = self.stopped(&tx, id)?;
        if task.scheduled_at.is_some() {
            task.scheduled_at = None;
            store::set_task_scheduled_at(&tx, id, None)?;
        }
        if task.spec.pending().is_some() {
            if bypass_queue {
                return Err(Error::InvalidInput(
                    "只有排队中的任务可以立即开始".to_owned(),
                ));
            }
            let entry = if lock(&self.browsing_pages).contains(&id) {
                prepare::Entry::Page
            } else {
                prepare::Entry::Fresh
            };
            return match run {
                Run::Resume => self.begin_flow(tx, applied, task, entry, false),
                Run::WriteRecorded => Err(Error::NotHls(id)),
                Run::InstallPlugin => {
                    Err(Error::InvalidInput(format!("{id}不是已定下的网页视频任务")))
                }
            };
        }
        lock(&self.browsing_pages).remove(&id);
        if task.spec.file().is_some() && task.work_dir.is_none() {
            return Err(Error::InvalidInput(
                "显式 POST 下载不可恢复或重试，请重新提交原始命令".to_owned(),
            ));
        }
        if bypass_queue && task.status != Status::Queued {
            return Err(Error::InvalidInput(
                "只有排队中的任务可以立即开始".to_owned(),
            ));
        }
        if run == Run::InstallPlugin {
            if task.spec.web().is_none_or(crate::WebSpec::page_tracks) {
                return Err(Error::InvalidInput(format!("{id}不是网页视频任务")));
            }
            if !self.plugins.available() {
                return Err(Error::PluginUnavailable);
            }
        }
        let needs_slot = spec_occupies_slot(&task.spec, run);
        let max_concurrent = usize::from(effective_limits(&store::settings(&tx)?).max_concurrent);
        let active = self.active_slots();
        if !bypass_queue && needs_slot && active >= max_concurrent {
            if task.status != Status::Queued {
                task.status = Status::Queued;
                store::set_status(&tx, id, &task.status)?;
                self.commit(tx, applied)?;
                if lock(&self.unconfirmed_sources).remove(&id).is_some() {
                    self.events.send(Event::SourceUnconfirmed {
                        id,
                        unconfirmed: None,
                    });
                }
                if lock(&self.offers).remove(&id).is_some() {
                    self.events.send(Event::Stage { id, stage: None });
                }
                self.events.send(Event::Changed {
                    task: Box::new(task.clone()),
                });
            } else {
                self.commit(tx, applied)?;
                if lock(&self.unconfirmed_sources).remove(&id).is_some() {
                    self.events.send(Event::SourceUnconfirmed {
                        id,
                        unconfirmed: None,
                    });
                }
                if lock(&self.offers).remove(&id).is_some() {
                    self.events.send(Event::Stage { id, stage: None });
                }
            }
            return Ok(task);
        }
        let job = match run {
            Run::Resume => {
                if let Some((source_page, plugin_id)) = self.live_refresh_plugin(&task) {
                    let settings = store::settings(&tx)?;
                    Launched::HlsLive(self.launch_live_refresh(
                        &task,
                        source_page,
                        plugin_id,
                        settings,
                    ))
                } else {
                    self.launch(&tx, &task, false, None)?
                }
            }
            Run::WriteRecorded => {
                if let Some(flv) = task.spec.flv_live() {
                    Launched::FlvLive(self.launch_flv_live_write_recorded(&task, flv))
                } else {
                    Launched::Hls(self.engine.merge_recorded(output_options(&task)?)?)
                }
            }
            Run::InstallPlugin => self.launch(&tx, &task, true, None)?,
        };
        task.status = Status::Running;
        task.write_only = run == Run::WriteRecorded;
        store::set_status(&tx, id, &task.status)?;
        store::set_write_only(&tx, id, task.write_only)?;
        let committed = self.commit(tx, applied);
        if committed.is_err() {
            // 任务目录是这个任务原有的：照常登记，停下后按暂停写存储（同样写不进时记为待补写）
            job.cancel();
        }
        // 先发开始了，再登记：这次运行的进度与结束都在这之后
        if committed.is_ok() {
            if lock(&self.unconfirmed_sources).remove(&id).is_some() {
                self.events.send(Event::SourceUnconfirmed {
                    id,
                    unconfirmed: None,
                });
            }
            if lock(&self.offers).remove(&id).is_some() {
                self.events.send(Event::Stage { id, stage: None });
            }
            self.events.send(Event::Changed {
                task: Box::new(task.clone()),
            });
        }
        // 名额未满时即使用户点了立即开始也正常占名额，避免把同时下载数变成上限 + 1
        let occupies_slot = needs_slot && (!bypass_queue || active < max_concurrent);
        self.track(&task, job, run, occupies_slot);
        committed.map(|()| task)
    }

    /// 新建时存储写不进而不要的任务：HLS 与文件的取消，等它停下，再删掉它建出的任务目录 `work_dir`，磁盘上还留下东西时
    /// 发 [`Event::Orphaned`]；别的还没跑，磁盘上没有它的东西。
    fn abandon(self: &Arc<Self>, job: Launched, work_dir: Option<PathBuf>) {
        job.cancel();
        let shared = self.clone();
        self.tracker.spawn(async move {
            let written = match job {
                Launched::Hls(job) => job.wait().await.map(|output| written(&output)),
                Launched::HlsLive(_)
                | Launched::FlvLive(_)
                | Launched::File(_)
                | Launched::Torrent(_)
                | Launched::Cloud(_)
                | Launched::Web(_) => return,
            };
            let work_dir = work_dir.expect("HLS 与文件任务有任务目录");
            let (paths, reason) = match written {
                Ok(paths) => (paths, "新建的任务没能记进存储，取消前已写出输出".to_owned()),
                // 已取消，错误只能是取消或取消前就出的错，任务都已不要
                Err(_) => match shared
                    .engine
                    .discard(&work_dir, Unsettled::Fail, &CancellationToken::new())
                    .await
                {
                    Ok(leftovers) if leftovers.is_empty() => return,
                    Ok(leftovers) => (
                        vec![work_dir],
                        leftovers
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join("；"),
                    ),
                    Err(error) => (vec![work_dir], error.to_string()),
                },
            };
            shared.events.send(Event::Orphaned { paths, reason });
        });
    }

    /// 登记运行中的任务 `task`，转发它的进度，等它停下后把状态写进存储并发出 [`Event::Ended`]。调用方须在运行时里。
    fn track(self: &Arc<Self>, task: &Task, job: Launched, run: Run, occupies_slot: bool) {
        self.speed.notify();
        match job {
            Launched::Hls(job) => self.track_hls(task, job, run, occupies_slot),
            Launched::HlsLive(live) => self.track_live_refresh(task, live, occupies_slot),
            Launched::FlvLive(flv) => self.track_flv_live(task, flv, occupies_slot),
            Launched::File(job) => self.track_file(task, job, occupies_slot),
            Launched::Torrent(job) => self.track_torrent(task, job, occupies_slot),
            Launched::Cloud(run) => self.track_cloud(task, run, occupies_slot),
            Launched::Web(run) => self.track_web(task, run, occupies_slot),
        }
    }

    /// 登记运行中的任务 `id`：暂停与放弃经它找到任务，返回的登记释放时去掉。
    fn register(
        self: &Arc<Self>,
        id: TaskId,
        control: Control,
        occupies_slot: bool,
    ) -> RunningGuard {
        self.register_entry(id, control, None, occupies_slot)
    }

    /// 同 [`Shared::register`]；`step` 为准备的一轮开始时的步骤（下载、录制的为 None）。这个任务已有登记时换掉它：
    /// 旧登记释放时不动新的。
    fn register_with(
        self: &Arc<Self>,
        id: TaskId,
        control: Control,
        step: Option<prepare::Step>,
    ) -> RunningGuard {
        self.register_entry(id, control, step, false)
    }

    fn register_entry(
        self: &Arc<Self>,
        id: TaskId,
        control: Control,
        step: Option<prepare::Step>,
        occupies_slot: bool,
    ) -> RunningGuard {
        let serial = self.serials.fetch_add(1, Ordering::Relaxed);
        let (stopped_tx, stopped) = watch::channel(false);
        let replaced = lock(&self.running).insert(
            id,
            Running {
                control,
                stopped,
                serial,
                step,
                seat: None,
                occupies_slot,
                closing: false,
            },
        );
        // 被顶掉的一轮的网页还开着（要等它看到取消才关）：名额留到它收尾时让出
        if let Some(mut replaced) = replaced
            && let Some(seat) = replaced.seat.take()
        {
            lock(&self.retired).insert(replaced.serial, seat);
        }
        RunningGuard {
            id,
            serial,
            shared: self.clone(),
            stopped: stopped_tx,
            started: Instant::now(),
        }
    }

    /// 任务 `id` 停下了：写结束状态、发事件、撤登记，随后触发完成后校验（若已完成）并唤醒排队中的下一任务。
    fn conclude(
        self: &Arc<Self>,
        id: TaskId,
        mut ending: Ending,
        leftovers: Vec<Leftover>,
        guard: RunningGuard,
    ) {
        guard.stamp(&mut ending);
        let finished_task = {
            let mut store = lock(&self.store);
            let saved = self.save_in(&mut store, id, &ending);
            let done_task = if ending.status == Status::Done {
                saved.as_ref().ok().cloned()
            } else {
                None
            };
            // 先在 store 锁内撤除 running 登记再广播结束事件，确保收到 Ended 或读到终态后立即 resume 绝不撞 Running(id)
            drop(guard);
            self.announce_in(&mut store, id, ending, None, leftovers, saved);
            done_task
        };
        self.speed.notify();
        self.drain_queue();
        if let Some(task) = finished_task
            && !self.maybe_start_checksum(&task)
        {
            self.maybe_enqueue_task_postprocess(&task);
        }
        self.schedule_wake.notify_one();
    }

    /// 若设置了完成后校验且任务输出为单个文件（含单文件 BT 种子，多文件目录自动跳过），在后台异步计算哈希、汇报进度并持久化。
    /// 在 `store` 锁内二次核对关闭状态与任务存在性并登记取消令牌，避免与 `forget` / `Service::close` 竞态；
    /// 读文件或写库失败均明确发出 [`Event::ChecksumFailed`]，写库失败时将结果记入待补写并在读取时叠加返回。
    /// 返回 `true` 表示已启动后台校验任务（校验通过后自动衔接后处理流水线）；返回 `false` 表示无需校验。
    fn maybe_start_checksum(self: &Arc<Self>, task: &Task) -> bool {
        let Some(path) = single_checksum_path(task) else {
            return false;
        };
        let id = task.id;
        let (mode, generation, cancel) = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return false;
            }
            let tx = match store.transaction() {
                Ok(tx) => tx,
                Err(error) => {
                    self.events.send(Event::ChecksumFailed {
                        id,
                        reason: error.to_string(),
                    });
                    return false;
                }
            };
            let settings = match store::settings(&tx) {
                Ok(settings) => settings,
                Err(error) => {
                    self.events.send(Event::ChecksumFailed {
                        id,
                        reason: error.to_string(),
                    });
                    return false;
                }
            };
            let current = match store::get(&tx, id) {
                Ok(Some(current)) => current,
                Ok(None) => return false,
                Err(error) => {
                    self.events.send(Event::ChecksumFailed {
                        id,
                        reason: error.to_string(),
                    });
                    return false;
                }
            };
            if current.status != Status::Done {
                return false;
            }
            let expected_algo = current
                .expected_checksum
                .as_deref()
                .and_then(crate::checksum::parse_expected)
                .map(|(algo, _)| algo);
            let mode = match (settings.checksum, expected_algo) {
                (crate::ChecksumMode::Off, None) => return false,
                (crate::ChecksumMode::Off, Some(crate::ChecksumAlgorithm::Sha256)) => {
                    crate::ChecksumMode::Sha256
                }
                (
                    crate::ChecksumMode::Off | crate::ChecksumMode::Sha256,
                    Some(crate::ChecksumAlgorithm::Md5),
                ) => crate::ChecksumMode::Sha256AndMd5,
                (mode, _) => mode,
            };
            let generation = self.serials.fetch_add(1, Ordering::Relaxed);
            let cancel = CancellationToken::new();
            if let Some((_, prev)) = lock(&self.checksums).insert(id, (generation, cancel.clone()))
            {
                prev.cancel();
            }
            (mode, generation, cancel)
        };
        let shared = self.clone();
        self.tracker.spawn(async move {
            let events = shared.events.clone();
            let cancel_c = cancel.clone();
            let path_c = path.clone();
            let computed = tokio::task::spawn_blocking(move || {
                match std::fs::metadata(&path_c) {
                    Ok(meta) if meta.is_dir() => return Ok(None),
                    Ok(meta) if !meta.is_file() => return Ok(None),
                    Ok(_) => {}
                    Err(err) => return Err(err),
                }
                crate::checksum::compute(&path_c, mode, &cancel_c, |done, total| {
                    if total > 0 {
                        events.send(Event::ChecksumProgress { id, done, total });
                    }
                })
                .map(Some)
            })
            .await
            .expect("文件校验阻塞任务不会 panic");
            let remove_if_current = || {
                let mut map = lock(&shared.checksums);
                if map.get(&id).is_some_and(|(g, _)| *g == generation) {
                    map.remove(&id);
                    shared.schedule_wake.notify_one();
                    true
                } else {
                    false
                }
            };
            if cancel.is_cancelled() {
                if remove_if_current() {
                    shared.events.send(Event::ChecksumProgress {
                        id,
                        done: 0,
                        total: 0,
                    });
                }
                return;
            }
            let checksums = match computed {
                Ok(Some(checksums)) if !checksums.is_empty() => checksums,
                Ok(_) => {
                    if remove_if_current() {
                        shared.events.send(Event::ChecksumProgress {
                            id,
                            done: 0,
                            total: 0,
                        });
                    }
                    return;
                }
                Err(err) => {
                    if remove_if_current() {
                        shared.events.send(Event::ChecksumProgress {
                            id,
                            done: 0,
                            total: 0,
                        });
                        shared.events.send(Event::ChecksumFailed {
                            id,
                            reason: err.to_string(),
                        });
                    }
                    return;
                }
            };
            let mut store = lock(&shared.store);
            // 在 store 锁内核对并摘除当前代号，彻底杜绝旧校验覆盖新校验（如追加 MD5）的竞态窗口。
            if cancel.is_cancelled() || !remove_if_current() {
                return;
            }
            let saved = shared.write_in(&mut store, |tx| {
                store::set_checksums(tx, id, &checksums)?;
                store::get(tx, id)?.ok_or(Error::NotFound(id))
            });
            let postprocess_task = match saved {
                Ok(task) => {
                    let checksum_ok = !matches!(
                        task.expected_checksum
                            .as_deref()
                            .map(|exp| crate::checksum::compare(&task.checksums, exp)),
                        Some(crate::ChecksumMatch::Mismatched { .. })
                    );
                    shared.events.send(Event::Changed {
                        task: Box::new(task.clone()),
                    });
                    checksum_ok.then_some(task)
                }
                Err(Error::NotFound(_)) => {
                    shared.events.send(Event::ChecksumProgress {
                        id,
                        done: 0,
                        total: 0,
                    });
                    None
                }
                Err(error) => {
                    assert!(
                        !error.violates_constraint(),
                        "{id}的校验值与存储表结构不一致：{error}"
                    );
                    lock(&shared.unsaved_checksums).insert(id, checksums);
                    let overlaid = if let Ok(task) = shared.task_in(&mut store, id) {
                        shared.events.send(Event::Changed {
                            task: Box::new(task.clone()),
                        });
                        Some(task)
                    } else {
                        shared.events.send(Event::ChecksumProgress {
                            id,
                            done: 0,
                            total: 0,
                        });
                        None
                    };
                    shared.events.send(Event::ChecksumFailed {
                        id,
                        reason: format!("校验结果保存失败（{error}），稍后会自动重试"),
                    });
                    overlaid
                }
            };
            drop(store);
            if let Some(task) = postprocess_task {
                shared.maybe_enqueue_task_postprocess(&task);
            }
        });
        true
    }

    /// 把任务 `id` 的结束状态 `ending` 写进存储，返回写了之后的任务；写不进时记为待补写（并上之前没写进的），报出
    /// 原因。调用方持着 `store` 锁。
    fn save_in(&self, store: &mut Store, id: TaskId, ending: &Ending) -> Result<Task, Error> {
        let saved = self.write_in(store, |tx| {
            save_ending(tx, id, ending)?;
            store::get(tx, id)?.ok_or(Error::NotFound(id))
        });
        if let Err(error) = &saved {
            // 违反约束的结束状态永远写不进：留着待补写会让之后的每次写入都失败
            assert!(
                !error.violates_constraint(),
                "{id}的结束状态与存储的表结构不一致：{error}"
            );
            // 之前的待补写这次也没写进：并进这一次，不丢它的运行时长
            let mut unsaved = lock(&self.unsaved);
            let pending = match unsaved.get(&id) {
                Some(earlier) => ending.clone().after(earlier),
                None => ending.clone(),
            };
            unsaved.insert(id, pending);
        }
        saved
    }

    /// 任务 `id` 的结束状态 `ending` 写进存储之后（`saved` 为结果）：发出 [`Event::Changed`]、[`Event::Stage`]（停下
    /// 等用户、`offer` 为可选项时）与 [`Event::Ended`]。调用方持着 `store` 锁、还没释放运行登记：别的操作的事件排不到
    /// 这几个之间或之前。
    fn announce_in(
        &self,
        store: &mut Store,
        id: TaskId,
        ending: Ending,
        offer: Option<Offer>,
        leftovers: Vec<Leftover>,
        saved: Result<Task, Error>,
    ) {
        let (task, unsaved) = match saved {
            Ok(task) => (Some(task), None),
            // 没写进的已记为待补写，照它读；这时读也读不出的不发 Changed，原因随 Ended 报出
            Err(error) => (self.task_in(store, id).ok(), Some(error.to_string())),
        };
        if let Some(task) = task {
            self.events.send(Event::Changed {
                task: Box::new(task),
            });
        }
        if let Some(offer) = offer {
            self.events.send(Event::Stage {
                id,
                stage: Some(Box::new(Stage::Asking(offer))),
            });
        }
        if matches!(ending.status, Status::Done | Status::DiscardUnfinished) {
            self.clear_ephemeral(id);
        }
        self.events.send(Event::Ended {
            id,
            status: ending.status,
            result: ending.result,
            total: ending.total,
            recording: ending.recording,
            leftovers,
            unsaved,
        });
    }

    /// 判断直播 HLS 任务在重试或续录时是否应先经认领插件重新解析 `source_page` 获取新鲜直播流地址。
    fn live_refresh_plugin(&self, task: &Task) -> Option<(Url, String)> {
        if !task.spec.hls().is_some_and(|hls| hls.live) {
            return None;
        }
        let source_page = task.spec.openable_source_page()?;
        if source_page == &task.spec.url {
            return None;
        }
        let Ok(solen_plugin::ClaimDecision::Plugin(plugin_id)) =
            self.plugins.claims().lookup_sync(source_page)
        else {
            return None;
        };
        if self.plugins.runner(&plugin_id).is_some()
            || self
                .plugins
                .state(&plugin_id)
                .is_some_and(|state| state.busy())
        {
            Some((source_page.clone(), plugin_id))
        } else {
            None
        }
    }

    /// 备好需先重解析来源页的直播任务：先向插件重新拉取最新直播流并按序探测可用候选，原子更新流地址后再启动核心录制引擎。
    fn launch_live_refresh(
        self: &Arc<Self>,
        task: &Task,
        source_page: Url,
        plugin_id: String,
        settings: Settings,
    ) -> LiveRun {
        let cancel = CancellationToken::new();
        let stop = CancellationToken::new();
        let active: Arc<Mutex<Option<JobControl>>> = Arc::new(Mutex::new(None));
        let shared = self.clone();
        let input = LiveRefreshInput {
            task: task.clone(),
            source_page,
            plugin_id,
            settings,
            cancel: cancel.clone(),
            stop: stop.clone(),
            active: active.clone(),
        };
        let work = Box::pin(async move { shared.run_live_refresh(input).await });
        LiveRun {
            cancel,
            stop,
            active,
            work,
        }
    }

    async fn run_live_refresh(self: &Arc<Self>, input: LiveRefreshInput) -> LiveRunOutcome {
        let LiveRefreshInput {
            task,
            source_page,
            plugin_id,
            settings,
            cancel,
            stop,
            active,
        } = input;
        let id = task.id;
        let run_job = |shared: Arc<Shared>,
                       current_task: Task,
                       job: Job,
                       run: Run,
                       active: Arc<Mutex<Option<JobControl>>>,
                       cancel: CancellationToken,
                       stop: CancellationToken| async move {
            let control = job.control();
            *lock(&active) = Some(control.clone());
            if cancel.is_cancelled() {
                control.cancel();
            } else if stop.is_cancelled() {
                control.stop();
            }
            let hls_spec = current_task.spec.hls().cloned();
            let live = hls_spec.as_ref().is_some_and(|hls| hls.live);
            let recording = crate::RecordingRun::resume(current_task.recording.clone());
            let done = CancellationToken::new();
            let forwarding = tokio::spawn(forward_hls(
                shared.clone(),
                id,
                control.clone(),
                current_task.total,
                recording,
                done.clone(),
            ));
            let result = job.wait().await;
            done.cancel();
            let mut forwarded = forwarding
                .await
                .expect("转发进度的任务不会 panic，运行时关闭时本任务也一起丢弃");
            shared.speed.clear_live_rate(id);
            let last = control.progress().borrow().clone();
            forwarded.recording.observe(&last);
            let vod = match &result {
                Ok(output) => output.live.is_none(),
                Err(_) => {
                    run == Run::Resume
                        && matches!(last.stage, JobStage::Downloading | JobStage::Writing)
                        && !(live && (forwarded.recorded || last.session.is_some()))
                }
            };
            let total = if vod && last.segments.total > 0 {
                Some(last.segments.total)
            } else {
                forwarded.total
            };
            let (status, result, leftovers) = match result {
                Ok(output) => {
                    shared.events.report_output(id, &output);
                    match finished_result(hls_spec.as_ref(), &output, last.duration).await {
                        Ok(result) => (Status::Done, Some(result), output.leftovers),
                        Err(failure) => (Status::Failed(failure), None, output.leftovers),
                    }
                }
                Err(hs_m3u8_core::Error::Cancelled) => (Status::Paused, None, Vec::new()),
                Err(error) => (Status::Failed(Failure::of(&error)), None, Vec::new()),
            };
            LiveRunOutcome {
                ending: Ending {
                    result,
                    total,
                    recording: forwarded.recording.finish(),
                    ..Ending::of(status)
                },
                leftovers,
            }
        };

        let clear_stage = || {
            self.events.send(Event::Stage { id, stage: None });
        };

        let fail_outcome = |kind: FailureKind, message: String| {
            clear_stage();
            LiveRunOutcome {
                ending: Ending::of(Status::Failed(Failure {
                    kind,
                    message,
                    detail: None,
                })),
                leftovers: Vec::new(),
            }
        };

        let stopped_before_record = || -> Result<Job, Box<LiveRunOutcome>> {
            clear_stage();
            let options = output_options(&task)
                .map_err(|err| Box::new(fail_outcome(FailureKind::Other, err.to_string())))?;
            self.engine.merge_recorded(options).map_err(|err| {
                Box::new(LiveRunOutcome {
                    ending: Ending::of(Status::Failed(Failure::of(&err))),
                    leftovers: Vec::new(),
                })
            })
        };

        if cancel.is_cancelled() {
            return LiveRunOutcome {
                ending: Ending::of(Status::Paused),
                leftovers: Vec::new(),
            };
        }
        if stop.is_cancelled() {
            return match stopped_before_record() {
                Ok(job) => {
                    run_job(
                        self.clone(),
                        task,
                        job,
                        Run::WriteRecorded,
                        active,
                        cancel,
                        stop,
                    )
                    .await
                }
                Err(outcome) => *outcome,
            };
        }

        self.events.send(Event::Stage {
            id,
            stage: Some(Box::new(prepare::Stage::Working(
                prepare::Step::Resolving {
                    plugin: plugin_id.clone(),
                },
            ))),
        });

        // 若插件正在更新/安装，等待其就绪（随时响应取消或停止）
        let mut changes = self.plugins.changes();
        loop {
            if cancel.is_cancelled() {
                clear_stage();
                return LiveRunOutcome {
                    ending: Ending::of(Status::Paused),
                    leftovers: Vec::new(),
                };
            }
            if stop.is_cancelled() {
                return match stopped_before_record() {
                    Ok(job) => {
                        run_job(
                            self.clone(),
                            task,
                            job,
                            Run::WriteRecorded,
                            active,
                            cancel,
                            stop,
                        )
                        .await
                    }
                    Err(outcome) => *outcome,
                };
            }
            if !self
                .plugins
                .state(&plugin_id)
                .is_some_and(|state| state.busy())
            {
                break;
            }
            tokio::select! {
                changed = changes.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                () = cancel.cancelled() => {
                    clear_stage();
                    return LiveRunOutcome {
                        ending: Ending::of(Status::Paused),
                        leftovers: Vec::new(),
                    };
                }
                () = stop.cancelled() => {
                    return match stopped_before_record() {
                        Ok(job) => {
                            run_job(
                                self.clone(),
                                task,
                                job,
                                Run::WriteRecorded,
                                active,
                                cancel,
                                stop,
                            )
                            .await
                        }
                        Err(outcome) => *outcome,
                    };
                }
            }
        }

        let Some(runner) = self.plugins.runner(&plugin_id) else {
            return fail_outcome(
                FailureKind::Plugin,
                self.plugins.unavailable_reason(&plugin_id),
            );
        };

        // 严格遵守跨源 Cookie 边界：仅当原流地址与来源页同属一个可注册域且无 HTTPS 降级时沿用任务头中的 Cookie；
        // 扩展授权的内存 Cookie 会由 resolving_with -> effective_plugin_cookies 按 source_page 精准注入。
        let same_site_page = crate::page::same_site(&task.spec.url, &source_page)
            && !(task.spec.url.scheme() == "https" && source_page.scheme() == "http");
        let page_cookie_headers: Vec<(String, String)> = if same_site_page {
            self.persistent_base_headers(id, &task.spec.headers)
                .into_iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                .collect()
        } else {
            Vec::new()
        };

        let resolve_cancel = cancel.child_token();
        let resolving = match self.resolving_with(
            runner,
            source_page.clone(),
            &page_cookie_headers,
            resolve_cancel.clone(),
            resolve::ResolveOptions {
                task_id: Some(id),
                account_id: task.plugin_account.clone(),
                preference: settings.web_preference,
                max_height: settings.max_height,
                route: task.proxy.clone(),
            },
        ) {
            Ok(fut) => fut,
            Err(error) => return fail_outcome(FailureKind::Other, error.to_string()),
        };

        let resolved = tokio::select! {
            res = resolving => res,
            () = stop.cancelled() => {
                resolve_cancel.cancel();
                if cancel.is_cancelled() {
                    clear_stage();
                    return LiveRunOutcome {
                        ending: Ending::of(Status::Paused),
                        leftovers: Vec::new(),
                    };
                }
                return match stopped_before_record() {
                    Ok(job) => {
                        run_job(
                            self.clone(),
                            task,
                            job,
                            Run::WriteRecorded,
                            active,
                            cancel,
                            stop,
                        )
                        .await
                    }
                    Err(outcome) => *outcome,
                };
            }
        };

        if cancel.is_cancelled() {
            clear_stage();
            return LiveRunOutcome {
                ending: Ending::of(Status::Paused),
                leftovers: Vec::new(),
            };
        }

        let proxy = task.proxy.effective(settings.proxy.clone());
        let probed = match resolved {
            Ok(resolve::PluginResolved::Media(resolved)) => match resolved.media.live {
                solen_plugin::Live::Now | solen_plugin::Live::Processing => {
                    if prepare::live_candidates(&resolved.media.formats, settings.max_height)
                        .is_empty()
                    {
                        return fail_outcome(
                            FailureKind::Unsupported,
                            "直播没有可直接录制的 HLS 或 DASH 清单".to_owned(),
                        );
                    }
                    self.events.send(Event::Stage {
                        id,
                        stage: Some(Box::new(prepare::Stage::Working(prepare::Step::Probing))),
                    });
                    let probe_cancel = cancel.child_token();
                    let probing = self.probe_live_candidates(
                        id,
                        &resolved.media.formats,
                        &proxy,
                        &settings,
                        true,
                        &probe_cancel,
                    );
                    let probe_res = tokio::select! {
                        res = probing => res,
                        () = stop.cancelled() => {
                            probe_cancel.cancel();
                            if cancel.is_cancelled() {
                                clear_stage();
                                return LiveRunOutcome {
                                    ending: Ending::of(Status::Paused),
                                    leftovers: Vec::new(),
                                };
                            }
                            return match stopped_before_record() {
                                Ok(job) => {
                                    run_job(
                                        self.clone(),
                                        task,
                                        job,
                                        Run::WriteRecorded,
                                        active,
                                        cancel,
                                        stop,
                                    )
                                    .await
                                }
                                Err(outcome) => *outcome,
                            };
                        }
                    };
                    match probe_res {
                        Ok(probed) => probed,
                        Err(prepare::LiveProbeError::Cancelled) => {
                            clear_stage();
                            return LiveRunOutcome {
                                ending: Ending::of(Status::Paused),
                                leftovers: Vec::new(),
                            };
                        }
                        Err(prepare::LiveProbeError::Core(error)) => {
                            clear_stage();
                            return LiveRunOutcome {
                                ending: Ending::of(Status::Failed(Failure::of(&error))),
                                leftovers: Vec::new(),
                            };
                        }
                        Err(prepare::LiveProbeError::InvalidHeaders(reason)) => {
                            return fail_outcome(FailureKind::Plugin, reason);
                        }
                        Err(prepare::LiveProbeError::NotLive) => {
                            return fail_outcome(
                                FailureKind::WebGone,
                                "主播当前未开播或直播已结束".to_owned(),
                            );
                        }
                        Err(prepare::LiveProbeError::Empty) => {
                            return fail_outcome(
                                FailureKind::Unsupported,
                                "直播没有可直接录制的 HLS 或 DASH 清单".to_owned(),
                            );
                        }
                    }
                }
                solen_plugin::Live::Upcoming => {
                    return fail_outcome(
                        FailureKind::WebGone,
                        "直播尚未开始，请开播后重试".to_owned(),
                    );
                }
                solen_plugin::Live::No | solen_plugin::Live::Recorded => {
                    return fail_outcome(
                        FailureKind::WebGone,
                        "主播当前未开播或直播已结束".to_owned(),
                    );
                }
            },
            Ok(resolve::PluginResolved::Redirect(redirect)) => {
                let Ok(url) = Url::parse(&redirect.url) else {
                    return fail_outcome(
                        FailureKind::Plugin,
                        "插件返回的重定向地址无效".to_owned(),
                    );
                };
                if !matches!(url.scheme(), "http" | "https") {
                    return fail_outcome(
                        FailureKind::Plugin,
                        "插件返回了不支持的直播协议".to_owned(),
                    );
                }
                for (name, value) in &redirect.headers {
                    if let Err(reason) = hs_m3u8_core::check_option_header(name, value) {
                        return fail_outcome(
                            FailureKind::Plugin,
                            format!("插件返回的请求头无效（{name}）：{reason}"),
                        );
                    }
                }
                self.events.send(Event::Stage {
                    id,
                    stage: Some(Box::new(prepare::Stage::Working(prepare::Step::Probing))),
                });
                let redirect_headers = prepare::merge_redirect_headers(
                    &source_page,
                    &url,
                    &page_cookie_headers,
                    &redirect.headers,
                );
                let probe_headers = if redirect_headers
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                {
                    redirect_headers.clone()
                } else {
                    self.with_extension_cookies_for_url(id, &url, &redirect_headers)
                };
                let mut source = Source::new(url.clone());
                source.preference = crate::preference::probe_preference(&settings);
                source.http.headers = probe_headers;
                source.http.proxy = proxy.clone();
                let probe_cancel = cancel.child_token();
                let probing = probe_cancel.run_until_cancelled(self.engine.probe(&source));
                let probe_res = tokio::select! {
                    res = probing => res,
                    () = stop.cancelled() => {
                        probe_cancel.cancel();
                        if cancel.is_cancelled() {
                            clear_stage();
                            return LiveRunOutcome {
                                ending: Ending::of(Status::Paused),
                                leftovers: Vec::new(),
                            };
                        }
                        return match stopped_before_record() {
                            Ok(job) => {
                                run_job(
                                    self.clone(),
                                    task,
                                    job,
                                    Run::WriteRecorded,
                                    active,
                                    cancel,
                                    stop,
                                )
                                .await
                            }
                            Err(outcome) => *outcome,
                        };
                    }
                };
                match probe_res {
                    Some(Ok(probe)) if !probe.live => {
                        return fail_outcome(
                            FailureKind::WebGone,
                            "主播当前未开播或直播已结束".to_owned(),
                        );
                    }
                    Some(Ok(probe)) => prepare::ProbedLiveStream {
                        url,
                        headers: redirect_headers,
                        probe,
                    },
                    None => {
                        clear_stage();
                        return LiveRunOutcome {
                            ending: Ending::of(Status::Paused),
                            leftovers: Vec::new(),
                        };
                    }
                    Some(Err(error)) => {
                        clear_stage();
                        return LiveRunOutcome {
                            ending: Ending::of(Status::Failed(Failure::of(&error))),
                            leftovers: Vec::new(),
                        };
                    }
                }
            }
            Ok(resolve::PluginResolved::Entries(_)) => {
                return fail_outcome(
                    FailureKind::WebGone,
                    "直播间地址未返回可录制的直播流".to_owned(),
                );
            }
            Err(solen_plugin::PluginError::Cancelled) => {
                clear_stage();
                return LiveRunOutcome {
                    ending: Ending::of(Status::Paused),
                    leftovers: Vec::new(),
                };
            }
            Err(solen_plugin::PluginError::Unsupported(_)) => {
                // 来源页命中了插件的 ask 规则但插件实际不支持（例如原任务由内置网页嗅探建单），沿用原流地址继续录制
                clear_stage();
                if cancel.is_cancelled() {
                    return LiveRunOutcome {
                        ending: Ending::of(Status::Paused),
                        leftovers: Vec::new(),
                    };
                }
                if stop.is_cancelled() {
                    return match stopped_before_record() {
                        Ok(job) => {
                            run_job(
                                self.clone(),
                                task,
                                job,
                                Run::WriteRecorded,
                                active,
                                cancel,
                                stop,
                            )
                            .await
                        }
                        Err(outcome) => *outcome,
                    };
                }
                let effective_headers =
                    self.effective_headers(id, &task.spec.url, &task.spec.headers);
                let mut req = match request(&task, proxy, &effective_headers, self.max_requests) {
                    Ok(req) => req,
                    Err(error) => return fail_outcome(FailureKind::Other, error.to_string()),
                };
                self.apply_task_cookies(id, &mut req.source);
                let job = match self.engine.start(req) {
                    Ok(job) => job,
                    Err(error) => {
                        return LiveRunOutcome {
                            ending: Ending::of(Status::Failed(Failure::of(&error))),
                            leftovers: Vec::new(),
                        };
                    }
                };
                return run_job(self.clone(), task, job, Run::Resume, active, cancel, stop).await;
            }
            Err(error) => {
                clear_stage();
                return LiveRunOutcome {
                    ending: Ending::of(Status::Failed(Failure::of_plugin(&error))),
                    leftovers: Vec::new(),
                };
            }
        };

        clear_stage();

        if cancel.is_cancelled() {
            return LiveRunOutcome {
                ending: Ending::of(Status::Paused),
                leftovers: Vec::new(),
            };
        }

        // 检查任务目录是否已有任意轨落盘分片（含纯字幕分片）；inspect 失败时保守视为已有分片，绝不覆写选轨偏好以免破坏目录兼容。
        let has_recorded = match &task.work_dir {
            Some(dir) => match self.engine.inspect(dir).await {
                Ok(Some(hs_m3u8_core::Saved::Hls(saved))) => {
                    saved.segments > 0 || saved.tracks.iter().any(|track| track.segments > 0)
                }
                Ok(_) => false,
                Err(_) => true,
            },
            None => false,
        };
        // 仅在 0 分片且原偏好与新流不兼容（或旧单变体按码率锁死）时更新偏好，保留用户在多变体选轨中的显式选择。
        let next_pref = if !has_recorded && let Some(hls) = task.spec.hls() {
            let current_pref = Preference::from(&hls.preference);
            let single_variant_locked = probed
                .probe
                .master
                .as_ref()
                .is_some_and(|master| master.variants.len() <= 1)
                && current_pref.variant != hs_m3u8_core::hls::VariantChoice::Best
                && current_pref.audio == hs_m3u8_core::hls::Renditions::Default
                && current_pref.subtitles == hs_m3u8_core::hls::Renditions::None;
            if single_variant_locked || !prepare::offered(&probed.probe, &current_pref) {
                StoredPreference::try_from(&prepare::default_preference(&probed.probe)).ok()
            } else {
                None
            }
        } else {
            None
        };

        // 严格遵守零落盘安全边界：
        // - 私密任务拆分全部敏感头进内存；
        // - 持有扩展内存 Cookie 的任务绝不把任何 Cookie/Cookie2 写入 SQLite（防插件将扩展 Cookie 透传落盘），
        //   本次运行需携带的流 Cookie 仅通过内存请求头传给核心引擎。
        let is_ephemeral = self.is_ephemeral(id);
        let has_ext_cookies = self.has_extension_cookies(id);
        let (mut stored_headers, secret_headers) = if is_ephemeral {
            let (safe, secret) = crate::browser::split_sensitive_headers(&probed.headers);
            (safe, Some(secret))
        } else {
            (probed.headers.clone(), None)
        };
        if !is_ephemeral && has_ext_cookies {
            stored_headers.retain(|(name, _)| {
                !name.eq_ignore_ascii_case("cookie") && !name.eq_ignore_ascii_case("cookie2")
            });
        }

        // 在 store 锁内二次核对取消、关闭、放弃与停止状态，闭合与 pause/discard/close/stop 的 TOCTOU 竞态窗口。
        let updated = {
            let mut store = lock(&self.store);
            if cancel.is_cancelled()
                || self.closed.load(Ordering::Relaxed)
                || lock(&self.discarding).contains(&id)
            {
                return LiveRunOutcome {
                    ending: Ending::of(Status::Paused),
                    leftovers: Vec::new(),
                };
            }
            if stop.is_cancelled() {
                drop(store);
                return match stopped_before_record() {
                    Ok(job) => {
                        run_job(
                            self.clone(),
                            task,
                            job,
                            Run::WriteRecorded,
                            active,
                            cancel,
                            stop,
                        )
                        .await
                    }
                    Err(outcome) => *outcome,
                };
            }
            let res = self.write_in(&mut store, |tx| {
                store::replace_hls_source_and_preference(
                    tx,
                    id,
                    &probed.url,
                    &stored_headers,
                    next_pref.as_ref(),
                )?;
                store::get(tx, id)?.ok_or(Error::NotFound(id))
            });
            match res {
                Ok(task) => {
                    if let Some(secret) = secret_headers {
                        lock(&self.ephemeral_headers).insert(id, secret);
                    }
                    task
                }
                Err(error) => return fail_outcome(FailureKind::Disk, error.to_string()),
            }
        };
        self.events.send(Event::Changed {
            task: Box::new(updated.clone()),
        });

        if cancel.is_cancelled() {
            return LiveRunOutcome {
                ending: Ending::of(Status::Paused),
                leftovers: Vec::new(),
            };
        }
        if stop.is_cancelled() {
            return match stopped_before_record() {
                Ok(job) => {
                    run_job(
                        self.clone(),
                        updated,
                        job,
                        Run::WriteRecorded,
                        active,
                        cancel,
                        stop,
                    )
                    .await
                }
                Err(outcome) => *outcome,
            };
        }

        // 若插件为目标流显式签发了 Cookie（且前文为守卫零落盘未写入 SQLite），本次运行在内存中保留该流 Cookie；
        // 否则按常规合并任务头与匹配目标流的扩展内存 Cookie。
        let probed_has_cookie = probed
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("cookie"));
        let effective_headers = if probed_has_cookie {
            probed.headers.clone()
        } else {
            self.effective_headers(id, &updated.spec.url, &updated.spec.headers)
        };
        let mut req = match request(&updated, proxy, &effective_headers, self.max_requests) {
            Ok(req) => req,
            Err(error) => return fail_outcome(FailureKind::Other, error.to_string()),
        };
        if !probed_has_cookie {
            self.apply_task_cookies(id, &mut req.source);
        }
        let job = match self.engine.start(req) {
            Ok(job) => job,
            Err(error) => {
                return LiveRunOutcome {
                    ending: Ending::of(Status::Failed(Failure::of(&error))),
                    leftovers: Vec::new(),
                };
            }
        };
        run_job(
            self.clone(),
            updated,
            job,
            Run::Resume,
            active,
            cancel,
            stop,
        )
        .await
    }

    /// 需刷新直播流地址任务的 [`Shared::track`]。
    fn track_live_refresh(self: &Arc<Self>, task: &Task, run: LiveRun, occupies_slot: bool) {
        let id = task.id;
        let guard = self.register(
            id,
            Control::HlsLive {
                cancel: run.cancel,
                stop: run.stop,
                active: run.active,
            },
            occupies_slot,
        );
        let shared = self.clone();
        self.tracker.spawn(async move {
            let outcome = run.work.await;
            shared.conclude(id, outcome.ending, outcome.leftovers, guard);
        });
    }

    /// 启动 HTTP-FLV 直播录制任务：实时流式无损封装、断流自动重连、分段落盘固化与跨重启续录。
    fn launch_flv_live(
        self: &Arc<Self>,
        task: &Task,
        spec: &crate::FlvLiveSpec,
        proxy: Proxy,
        headers: Vec<(String, String)>,
    ) -> Result<FlvLiveRun, Error> {
        let work_dir = task.work_dir.clone().ok_or(Error::NoWorkDir(task.id))?;
        let cancel = CancellationToken::new();
        let stop = CancellationToken::new();
        let id = task.id;
        let shared = self.clone();
        let url = task.spec.url.clone();
        let output_path = spec.path.clone();
        let container = spec.container;
        let overwrite = task.overwrite;
        let max_duration = spec.max_duration_secs.map(Duration::from_secs);
        let existing_segments = task.flv_segments.clone();
        let recording_log = task.recording.clone();
        let refresh_source = self.flv_live_refresh_plugin(task);
        let task_clone = task.clone();

        let (progress_tx, progress_rx) = watch::channel(crate::FlvLiveProgress {
            stage: crate::FlvLiveStage::Connecting,
            duration: Duration::from_millis(
                existing_segments
                    .iter()
                    .map(|s| s.duration_ms)
                    .fold(0, u64::saturating_add),
            ),
            bytes: existing_segments
                .iter()
                .map(|s| s.bytes)
                .fold(0, u64::saturating_add),
            current_segment: existing_segments
                .iter()
                .map(|s| s.index)
                .max()
                .unwrap_or(0)
                .saturating_add(1),
            completed_segments: existing_segments.len(),
            reconnect_attempts: 0,
            interruptions: 0,
            last_error: None,
            max_duration,
        });

        let on_segment_sealed: crate::flv_live::SegmentSealedFn = {
            let shared = self.clone();
            Arc::new(move |segs: &[crate::FlvLiveSegment]| {
                if let Ok(Some(updated)) = shared.write(|tx| {
                    store::set_flv_segments(tx, id, segs)?;
                    store::get(tx, id)
                }) {
                    shared.events.send(Event::Changed {
                        task: Box::new(updated),
                    });
                }
            })
        };

        let on_bytes: crate::flv_live::BytesCallbackFn = {
            let speed = self.speed.clone();
            Arc::new(move |delta: u64| {
                speed.record_live_bytes(id, delta);
            })
        };

        let refresh_url: Option<crate::flv_live::RefreshUrlFn> =
            refresh_source.map(|(source_page, plugin_id)| {
                let shared = self.clone();
                let proxy_for_refresh = proxy.clone();
                let plugin_account = task_clone.plugin_account.clone();
                let task_proxy = task_clone.proxy.clone();
                // 仅在启动时按原始任务地址与来源页同站规则快照一次页面 Cookie，
                // 避免后续重解析切到跨源 CDN 后将 CDN Cookie 泄露给来源页或误清页面 Cookie。
                let same_site_page = crate::page::same_site(&task_clone.spec.url, &source_page)
                    && !(task_clone.spec.url.scheme() == "https" && source_page.scheme() == "http");
                let initial_page_cookie_headers: Vec<(String, String)> = if same_site_page {
                    self.persistent_base_headers(id, &task_clone.spec.headers)
                        .into_iter()
                        .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                        .collect()
                } else {
                    Vec::new()
                };
                let fn_arc: crate::flv_live::RefreshUrlFn =
                    Arc::new(move |refresh_cancel: CancellationToken| {
                        let shared = shared.clone();
                        let source_page = source_page.clone();
                        let plugin_id = plugin_id.clone();
                        let plugin_account = plugin_account.clone();
                        let task_proxy = task_proxy.clone();
                        let proxy_ref = proxy_for_refresh.clone();
                        let page_cookie_headers = initial_page_cookie_headers.clone();
                        Box::pin(async move {
                            let Ok(settings) = shared.settings() else {
                                return crate::flv_live::FlvUrlRefresh::TemporaryError(
                                    "无法读取应用设置".to_owned(),
                                );
                            };
                            let Some(runner) = shared.plugins.runner(&plugin_id) else {
                                return crate::flv_live::FlvUrlRefresh::TemporaryError(
                                    shared.plugins.unavailable_reason(&plugin_id),
                                );
                            };
                            let fut = match shared.resolving_with(
                                runner,
                                source_page.clone(),
                                &page_cookie_headers,
                                refresh_cancel.child_token(),
                                resolve::ResolveOptions {
                                    task_id: Some(id),
                                    account_id: plugin_account,
                                    preference: settings.web_preference,
                                    max_height: settings.max_height,
                                    route: task_proxy,
                                },
                            ) {
                                Ok(f) => f,
                                Err(e) => {
                                    return crate::flv_live::FlvUrlRefresh::TemporaryError(
                                        e.to_string(),
                                    );
                                }
                            };

                            let persist_and_return =
                                |new_url: Url, new_headers: Vec<(String, String)>| {
                                    // 严格遵循与 run_live_refresh 一致的零落盘安全边界：
                                    // 私密任务拆分敏感头进内存；持有扩展内存 Cookie 的任务绝不将 Cookie/Cookie2 落盘。
                                    let is_ephemeral = shared.is_ephemeral(id);
                                    let has_ext_cookies = shared.has_extension_cookies(id);
                                    let (mut stored_headers, secret_headers) = if is_ephemeral {
                                        let (safe, secret) =
                                            crate::browser::split_sensitive_headers(&new_headers);
                                        (safe, Some(secret))
                                    } else {
                                        (new_headers.clone(), None)
                                    };
                                    if !is_ephemeral && has_ext_cookies {
                                        stored_headers.retain(|(name, _)| {
                                            !name.eq_ignore_ascii_case("cookie")
                                                && !name.eq_ignore_ascii_case("cookie2")
                                        });
                                    }
                                    {
                                        let mut store = lock(&shared.store);
                                        if refresh_cancel.is_cancelled()
                                            || shared.closed.load(Ordering::Relaxed)
                                            || lock(&shared.discarding).contains(&id)
                                        {
                                            return crate::flv_live::FlvUrlRefresh::TemporaryError(
                                                "已取消刷新直播地址".to_owned(),
                                            );
                                        }
                                        if let Err(err) = shared.write_in(&mut store, |tx| {
                                            store::replace_hls_source_and_preference(
                                                tx,
                                                id,
                                                &new_url,
                                                &stored_headers,
                                                None,
                                            )
                                        }) {
                                            return crate::flv_live::FlvUrlRefresh::TemporaryError(
                                                format!("保存刷新后的直播地址失败：{err}"),
                                            );
                                        }
                                        if let Some(secret) = secret_headers {
                                            lock(&shared.ephemeral_headers).insert(id, secret);
                                        }
                                    }
                                    // 直接基于本次新解析出的 new_headers 构造当次请求头，不经 stored_headers 回读旧源 ephemeral_headers，
                                    // 彻底杜绝旧源凭据跨源串流与 Cookie2 丢失。
                                    let eff = if new_headers.iter().any(|(name, _)| {
                                        name.eq_ignore_ascii_case("cookie")
                                            || name.eq_ignore_ascii_case("cookie2")
                                    }) {
                                        new_headers
                                    } else {
                                        shared.with_extension_cookies_for_url(
                                            id,
                                            &new_url,
                                            &new_headers,
                                        )
                                    };
                                    crate::flv_live::FlvUrlRefresh::Updated {
                                        url: new_url,
                                        headers: eff,
                                    }
                                };

                            match fut.await {
                                Ok(resolve::PluginResolved::Media(resolved)) => {
                                    match resolved.media.live {
                                        solen_plugin::Live::Now
                                        | solen_plugin::Live::Processing => {
                                            match shared
                                                .probe_flv_live_candidates(
                                                    id,
                                                    &resolved.media.formats,
                                                    &proxy_ref,
                                                    &settings,
                                                    Some(resolved.media.title.as_str()),
                                                    &refresh_cancel,
                                                )
                                                .await
                                            {
                                                Ok((new_url, new_headers, _)) => {
                                                    persist_and_return(new_url, new_headers)
                                                }
                                                Err(err) => {
                                                    crate::flv_live::FlvUrlRefresh::TemporaryError(
                                                        err.message,
                                                    )
                                                }
                                            }
                                        }
                                        solen_plugin::Live::No
                                        | solen_plugin::Live::Recorded
                                        | solen_plugin::Live::Upcoming => {
                                            crate::flv_live::FlvUrlRefresh::Offline
                                        }
                                    }
                                }
                                Ok(resolve::PluginResolved::Redirect(r)) => {
                                    let Ok(new_url) = Url::parse(&r.url) else {
                                        return crate::flv_live::FlvUrlRefresh::TemporaryError(
                                            "插件返回的重定向地址无效".to_owned(),
                                        );
                                    };
                                    if !matches!(new_url.scheme(), "http" | "https") {
                                        return crate::flv_live::FlvUrlRefresh::TemporaryError(
                                            "插件返回了不支持的直播协议".to_owned(),
                                        );
                                    }
                                    for (name, value) in &r.headers {
                                        if let Err(reason) =
                                            hs_m3u8_core::check_option_header(name, value)
                                        {
                                            return crate::flv_live::FlvUrlRefresh::TemporaryError(
                                                format!("插件返回的请求头无效（{name}）：{reason}"),
                                            );
                                        }
                                    }
                                    let redirect_headers = prepare::merge_redirect_headers(
                                        &source_page,
                                        &new_url,
                                        &page_cookie_headers,
                                        &r.headers,
                                    );
                                    let probe_headers = if redirect_headers
                                        .iter()
                                        .any(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                                    {
                                        redirect_headers.clone()
                                    } else {
                                        shared.with_extension_cookies_for_url(
                                            id,
                                            &new_url,
                                            &redirect_headers,
                                        )
                                    };
                                    match crate::flv_live::probe_http_flv(
                                        &new_url,
                                        &probe_headers,
                                        &proxy_ref,
                                        None,
                                        &refresh_cancel,
                                    )
                                    .await
                                    {
                                        Ok(_) => persist_and_return(new_url, redirect_headers),
                                        Err(err) => crate::flv_live::FlvUrlRefresh::TemporaryError(
                                            err.message,
                                        ),
                                    }
                                }
                                Ok(resolve::PluginResolved::Entries(_)) => {
                                    crate::flv_live::FlvUrlRefresh::TemporaryError(
                                        "插件返回了列表而非直播流".to_owned(),
                                    )
                                }
                                Err(e) => {
                                    crate::flv_live::FlvUrlRefresh::TemporaryError(e.to_string())
                                }
                            }
                        })
                    });
                fn_arc
            });

        let work = Box::pin({
            let cancel = cancel.clone();
            let stop = stop.clone();
            async move {
                let done = CancellationToken::new();
                let shared_fwd = shared.clone();
                let forwarding = tokio::spawn(throttled(progress_rx, done.clone(), move |p| {
                    shared_fwd.events.send(Event::FlvLiveProgress {
                        id,
                        progress: Box::new(p),
                    });
                }));
                let outcome = crate::flv_live::record_http_flv(crate::flv_live::FlvLiveRunInput {
                    url,
                    headers,
                    proxy,
                    output_path,
                    work_dir,
                    container,
                    overwrite,
                    max_duration,
                    existing_segments,
                    recording_log,
                    policy: crate::flv_live::FlvLivePolicy::default(),
                    cancel,
                    stop,
                    progress_tx,
                    refresh_url,
                    on_segment_sealed: Some(on_segment_sealed),
                    on_bytes: Some(on_bytes),
                })
                .await;
                done.cancel();
                let _ = forwarding.await;
                shared.speed.clear_live_rate(id);
                shared.speed.notify();
                outcome
            }
        });

        Ok(FlvLiveRun { cancel, stop, work })
    }

    /// 离线写出 HTTP-FLV 已安全封尾的分段清单并结单。
    fn launch_flv_live_write_recorded(&self, task: &Task, spec: &crate::FlvLiveSpec) -> FlvLiveRun {
        let cancel = CancellationToken::new();
        let stop = CancellationToken::new();
        let output_path = spec.path.clone();
        let container = spec.container;
        let overwrite = task.overwrite;
        let segments = task.flv_segments.clone();
        let recording = task.recording.clone();
        let work_dir = task.work_dir.clone();
        let work = Box::pin(async move {
            if let Some(dir) = work_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
            match crate::flv_live::finalize_flv_segments(
                &output_path,
                container,
                overwrite,
                segments.clone(),
            ) {
                Ok(fin) => crate::flv_live::FlvLiveOutcome::Done {
                    segments: fin.segments,
                    duration: fin.duration,
                    bytes: fin.bytes,
                    resolution: fin.resolution,
                    media: fin.media,
                    recording: recording.valid().then_some(recording),
                },
                Err(failure) => crate::flv_live::FlvLiveOutcome::Failed {
                    failure,
                    segments,
                    recording: recording.valid().then_some(recording),
                },
            }
        });
        FlvLiveRun { cancel, stop, work }
    }

    fn flv_live_refresh_plugin(&self, task: &Task) -> Option<(Url, String)> {
        task.spec.flv_live()?;
        let source_page = task.spec.openable_source_page()?;
        if source_page == &task.spec.url {
            return None;
        }
        let Ok(solen_plugin::ClaimDecision::Plugin(plugin_id)) =
            self.plugins.claims().lookup_sync(source_page)
        else {
            return None;
        };
        if self.plugins.runner(&plugin_id).is_some()
            || self
                .plugins
                .state(&plugin_id)
                .is_some_and(|state| state.busy())
        {
            Some((source_page.clone(), plugin_id))
        } else {
            None
        }
    }

    /// HTTP-FLV 直播任务的 [`Shared::track`]。
    fn track_flv_live(self: &Arc<Self>, task: &Task, run: FlvLiveRun, occupies_slot: bool) {
        let id = task.id;
        let guard = self.register(
            id,
            Control::FlvLive {
                cancel: run.cancel,
                stop: run.stop,
            },
            occupies_slot,
        );
        let shared = self.clone();
        self.tracker.spawn(async move {
            let outcome = run.work.await;
            let ending = match outcome {
                crate::flv_live::FlvLiveOutcome::Done {
                    segments,
                    duration,
                    bytes,
                    resolution,
                    media,
                    recording,
                } => Ending {
                    result: Some(Finished {
                        duration: (duration > Duration::ZERO).then_some(duration),
                        bytes,
                        segment_bytes: false,
                        resolution,
                        media: Some(media),
                    }),
                    recording,
                    flv_segments: Some(segments),
                    ..Ending::of(Status::Done)
                },
                crate::flv_live::FlvLiveOutcome::Paused {
                    segments,
                    recording,
                } => Ending {
                    recording,
                    flv_segments: Some(segments),
                    ..Ending::of(Status::Paused)
                },
                crate::flv_live::FlvLiveOutcome::Failed {
                    failure,
                    segments,
                    recording,
                } => Ending {
                    recording,
                    flv_segments: Some(segments),
                    ..Ending::of(Status::Failed(failure))
                },
            };
            shared.conclude(id, ending, Vec::new(), guard);
        });
    }

    /// HLS 任务的 [`Shared::track`]：下载开始后的点播总片数与存储里记着的不同时记下。
    fn track_hls(self: &Arc<Self>, task: &Task, job: Job, run: Run, occupies_slot: bool) {
        let (id, total) = (task.id, task.total);
        let hls_spec = task.spec.hls().cloned();
        let live = hls_spec.as_ref().is_some_and(|hls| hls.live);
        let recording = crate::RecordingRun::resume(task.recording.clone());
        let control = job.control();
        let guard = self.register(id, Control::Hls(control.clone()), occupies_slot);
        let shared = self.clone();
        self.tracker.spawn(async move {
            let done = CancellationToken::new();
            let forwarding = tokio::spawn(forward_hls(
                shared.clone(),
                id,
                control.clone(),
                total,
                recording,
                done.clone(),
            ));
            let result = job.wait().await;
            done.cancel();
            let mut forwarded = forwarding
                .await
                .expect("转发进度的任务不会 panic，运行时关闭时本任务也一起丢弃");
            shared.speed.clear_live_rate(id);
            // 转发按节流取样，下得快时可能没见过下载阶段；按最后的进度再定一次点播的总片数。停在下载或写出阶段的，
            // 请求不开录制的必是点播，开了录制的要没见过录制阶段才是
            let last = control.progress().borrow().clone();
            forwarded.recording.observe(&last);
            let vod = match &result {
                Ok(output) => output.live.is_none(),
                // 只写出已录的必是直播
                Err(_) => {
                    run == Run::Resume
                        && matches!(last.stage, JobStage::Downloading | JobStage::Writing)
                        && !(live && (forwarded.recorded || last.session.is_some()))
                }
            };
            let total = if vod && last.segments.total > 0 {
                Some(last.segments.total)
            } else {
                forwarded.total
            };
            let (status, result, leftovers) = match result {
                Ok(output) => {
                    shared.events.report_output(id, &output);
                    match finished_result(hls_spec.as_ref(), &output, last.duration).await {
                        Ok(result) => (Status::Done, Some(result), output.leftovers),
                        Err(failure) => (Status::Failed(failure), None, output.leftovers),
                    }
                }
                Err(hs_m3u8_core::Error::Cancelled) => (Status::Paused, None, Vec::new()),
                Err(error) => (Status::Failed(Failure::of(&error)), None, Vec::new()),
            };
            let ending = Ending {
                result,
                total,
                recording: forwarded.recording.finish(),
                ..Ending::of(status)
            };
            shared.conclude(id, ending, leftovers, guard);
        });
    }

    /// 文件任务的 [`Shared::track`]。
    fn track_file(self: &Arc<Self>, task: &Task, run: FileRun, occupies_slot: bool) {
        let id = task.id;
        let output_path = task.spec.file().map(|f| f.path.clone());
        let guard = self.register(
            id,
            Control::File {
                cancel: run.cancel.clone(),
                speed_limit: run.speed_limit.clone(),
            },
            occupies_slot,
        );
        let shared = self.clone();
        self.tracker.spawn(async move {
            let result = run.work.await;
            let (status, result, leftovers) = match result {
                Ok(output) => {
                    let bytes = output.bytes;
                    let result = if let Some(path) = output_path
                        && crate::is_playable_media(&path)
                    {
                        tokio::task::spawn_blocking(move || {
                            probe_playable_file_finished(&path, bytes)
                        })
                        .await
                        .unwrap_or_else(|_| Finished::files(bytes))
                    } else {
                        Finished::files(bytes)
                    };
                    (Status::Done, Some(result), output.leftovers)
                }
                Err(hs_m3u8_core::Error::Cancelled) => (Status::Paused, None, Vec::new()),
                Err(error) => (Status::Failed(Failure::of(&error)), None, Vec::new()),
            };
            let ending = Ending {
                result,
                ..Ending::of(status)
            };
            shared.conclude(id, ending, leftovers, guard);
        });
    }

    /// 对已完成但尚未记录 `MediaSummary` 的可播放直链单文件任务执行离线探测回填。
    async fn backfill_file_media_summary(
        self: &Arc<Self>,
        id: TaskId,
    ) -> Result<Option<Task>, Error> {
        let (path, expected_bytes) = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            if lock(&self.discarding).contains(&id) {
                return Ok(None);
            }
            let task = self.task_in(&mut store, id)?;
            if task.status != Status::Done {
                return Ok(None);
            }
            let Some(file) = task.spec.file() else {
                return Ok(None);
            };
            if !crate::is_playable_media(&file.path) {
                return Ok(None);
            }
            let Some(res) = task.result.as_ref() else {
                return Ok(None);
            };
            if res.media.is_some() {
                return Ok(None);
            }
            (file.path.clone(), res.bytes)
        };

        let path_for_probe = path.clone();
        let probed = tokio::task::spawn_blocking(move || {
            let meta = std::fs::symlink_metadata(&path_for_probe).ok()?;
            if !meta.file_type().is_file() || meta.len() != expected_bytes {
                return None;
            }
            let finished = probe_playable_file_finished(&path_for_probe, expected_bytes);
            finished.media.is_some().then_some(finished)
        })
        .await
        .ok()
        .flatten();

        let Some(finished) = probed else {
            return Ok(None);
        };

        let updated = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            if lock(&self.discarding).contains(&id) {
                return Ok(None);
            }
            let written = self.write_in(&mut store, |tx| {
                let Some(current) = store::get(tx, id)? else {
                    return Ok(None);
                };
                if current.status != Status::Done
                    || current.spec.file().is_none_or(|f| f.path != path)
                    || current
                        .result
                        .as_ref()
                        .is_none_or(|r| r.media.is_some() || r.bytes != expected_bytes)
                {
                    return Ok(None);
                }
                store::set_result(tx, id, &finished)?;
                store::get(tx, id)
            })?;
            if let Some(ref task) = written {
                self.events.send(Event::Changed {
                    task: Box::new(task.clone()),
                });
            }
            written
        };
        Ok(updated)
    }

    /// BT 任务的 [`Shared::track`]：停下时要到的续传数据随结束状态写进存储。
    fn track_torrent(self: &Arc<Self>, task: &Task, run: TorrentRun, occupies_slot: bool) {
        let id = task.id;
        let guard = self.register(
            id,
            Control::Torrent {
                cancel: run.cancel.clone(),
                speed_limit: run.speed_limit.clone(),
                save_resume: run.save_resume.clone(),
            },
            occupies_slot,
        );
        let shared = self.clone();
        self.tracker.spawn(async move {
            let ended = run.work.await;
            let (status, result) = match ended.outcome {
                Outcome::Finished(bytes) => (Status::Done, Some(Finished::files(bytes))),
                Outcome::Paused => (Status::Paused, None),
                Outcome::Failed(failure) => (Status::Failed(failure), None),
            };
            let finished = status == Status::Done;
            let ending = Ending {
                result,
                resume: ended.resume,
                seeding: finished.then_some(ended.seeder.is_some()),
                ..Ending::of(status)
            };
            shared.conclude(id, ending, Vec::new(), guard);
            if let Some(seeder) = ended.seeder {
                shared.track_seeding(id, async move { Ok(seeder) });
            }
        });
    }

    /// 云离线任务的 [`Shared::track`]。
    fn track_cloud(self: &Arc<Self>, task: &Task, run: cloud::CloudRun, occupies_slot: bool) {
        let id = task.id;
        let cancel = run.cancel.clone();
        let guard = self.register(
            id,
            Control::Cloud {
                cancel: run.cancel.clone(),
                speed_limit: run.speed_limit.clone(),
            },
            occupies_slot,
        );
        let shared = self.clone();
        self.tracker.spawn(async move {
            let (outcome, leftovers) = run.work.await;
            if matches!(outcome, cloud::Outcome::Queued) {
                // 网盘离线完成后转入排队：只落库 Queued 并发 Changed，绝不发 Event::Ended；
                // 若此时用户已暂停或服务关闭，按 Paused 正常走 conclude 结束
                let paused = {
                    let mut store = lock(&shared.store);
                    if cancel.is_cancelled() || shared.closed.load(Ordering::Relaxed) {
                        Some(guard)
                    } else {
                        let mut ending = Ending::of(Status::Queued);
                        guard.stamp(&mut ending);
                        let saved = shared.save_in(&mut store, id, &ending);
                        let task = saved.ok().or_else(|| shared.task_in(&mut store, id).ok());
                        if let Some(task) = task {
                            shared.events.send(Event::Changed {
                                task: Box::new(task),
                            });
                        }
                        drop(guard);
                        None
                    }
                };
                if let Some(guard) = paused {
                    shared.conclude(id, Ending::of(Status::Paused), leftovers, guard);
                } else {
                    shared.speed.notify();
                    shared.drain_queue();
                }
                return;
            }
            let (status, result) = cloud::ending(outcome);
            let ending = Ending {
                result,
                ..Ending::of(status)
            };
            shared.conclude(id, ending, leftovers, guard);
        });
    }

    /// 网页视频任务的 [`Shared::track`]：完成且写进了存储之后才删任务目录（里面有换上输出的标记，见
    /// `web_task::placed`）：写进之前中断的，下次开始时据它认出输出是自己的。
    fn track_web(self: &Arc<Self>, task: &Task, run: web_task::WebRun, occupies_slot: bool) {
        let id = task.id;
        let work_dir = task.work_dir.clone();
        let plugin_id = task
            .spec
            .web()
            .map(|w| w.plugin.clone())
            .unwrap_or_default();
        let plugin_account = task.plugin_account.clone();
        let saved_bytes = run.saved_bytes.clone();
        let guard = self.register(
            id,
            Control::Web {
                cancel: run.cancel.clone(),
                speed_limit: run.speed_limit.clone(),
            },
            occupies_slot,
        );
        let shared = self.clone();
        self.tracker.spawn(async move {
            let (outcome, leftovers) = run.work.await;
            let (status, result, account_wait) = web_task::ending(outcome);
            let persisted_saved = if status == Status::Done {
                Some(0)
            } else {
                Some(saved_bytes.load(Ordering::Relaxed))
            };
            let mut ending = Ending {
                result,
                account_wait: account_wait.clone(),
                web_saved_bytes: persisted_saved,
                ..Ending::of(status)
            };
            guard.stamp(&mut ending);
            let done_task = if ending.status == Status::Done {
                // 完成分支保持先写库再清理，仅在落库成功后删暂存与 work_dir，守住 PLACING 崩溃恢复契约。
                let saved = shared.save_in(&mut lock(&shared.store), id, &ending);
                if saved.is_ok() {
                    shared
                        .clean_web_plugin_artifacts(&plugin_id, plugin_account.as_deref(), id)
                        .await;
                    if let Some(work_dir) = work_dir
                        && let Err(error) = web_task::remove_work_dir(&work_dir).await
                    {
                        // 输出已写好，留下的目录不影响结果
                        shared.events.send(Event::Orphaned {
                            paths: vec![work_dir],
                            reason: error.to_string(),
                        });
                    }
                }
                let mut store = lock(&shared.store);
                let done_task = saved.as_ref().ok().cloned();
                drop(guard);
                shared.announce_in(&mut store, id, ending, None, leftovers, saved);
                done_task
            } else {
                // 非 Done（Failed / Paused / Waiting）无需异步清理，在单一 store 锁内原子完成落库、撤登记与广播，
                // 彻底消除 Failed 落库后到 drop(guard) 之间的 Running(TaskId) 竞态窗口。
                let mut store = lock(&shared.store);
                let saved = shared.save_in(&mut store, id, &ending);
                let offer = account_wait.map(|wait| {
                    let offer =
                        prepare::Offer::AccountRequired(shared.build_account_offer(&wait, None));
                    lock(&shared.offers)
                        .insert(id, prepare::Asked::account_required(offer.clone(), wait));
                    offer
                });
                drop(guard);
                shared.announce_in(&mut store, id, ending, offer, leftovers, saved);
                None
            };
            shared.speed.notify();
            shared.drain_queue();
            if let Some(task) = done_task {
                shared.maybe_start_checksum(&task);
            }
        });
    }
}

/// [`Shared::establish`] 交给提交闭包的已定稿规格与选项。
pub(super) struct Established<'a> {
    pub spec: &'a TaskSpec,
    pub work_dir: Option<PathBuf>,
    pub resume: Option<Vec<u8>>,
    pub overwrite: bool,
    pub renamed_from: Option<&'a str>,
    pub plugin_account: Option<&'a str>,
}

/// [`Shared::establish`] 的结果：定下成功，或命中重名询问停下等用户决定。
#[derive(Debug)]
enum EstablishOutcome {
    Settled,
    Duplicate(DuplicateOffer),
}

/// 判断已定下规格 `spec` 在以 `run` 方式启动时是否占用「同时下载数」并发名额。
/// 直播录制、只写出已录的、以及云离线尚未进入本地取回（`root == None`）的等网盘阶段不占名额。
fn spec_occupies_slot(spec: &TaskSpec, run: Run) -> bool {
    if run == Run::WriteRecorded {
        return false;
    }
    match &spec.kind {
        Kind::Pending(_) | Kind::FlvLive(_) => false,
        Kind::Hls(hls) => !hls.live,
        Kind::Cloud(cloud) => cloud.root.is_some(),
        Kind::File(_) | Kind::Torrent(_) | Kind::Web(_) => true,
    }
}

/// 返回适合做完成后单文件校验的路径（含单文件 BT 种子；多文件种子/多段直播/云离线目录会在读取元数据时自动跳过）。
fn single_checksum_path(task: &Task) -> Option<PathBuf> {
    match &task.spec.kind {
        Kind::File(file) => Some(file.path.clone()),
        Kind::Hls(hls) => match &hls.output {
            OutputSpec::Mp4(path)
            | OutputSpec::Matroska(path)
            | OutputSpec::Both { mp4: path, .. } => Some(path.clone()),
            OutputSpec::Hls(_) => None,
        },
        Kind::Web(web) => Some(web.path.clone()),
        Kind::FlvLive(_) => {
            (task.flv_segments.len() == 1).then(|| task.flv_segments[0].path.clone())
        }
        Kind::Cloud(cloud) => cloud.root.clone(),
        Kind::Torrent(torrent) => Some(torrent.root.clone()),
        Kind::Pending(_) => None,
    }
}

/// 每秒根据各通道实际下载吞吐在 `hs-m3u8-core`、BT 与插件 `download` 中转之间动态分配全局下载限速。
async fn run_speed_allocator(shared: Weak<Shared>) {
    let mut prev_plugin_bytes = 0u64;
    let mut last_tick = Instant::now();
    let mut last_error: Option<String> = None;
    type MultiplexCapSnapshot = (
        std::collections::BTreeMap<solen_plugin::SlotKey, Option<u64>>,
        Option<u64>,
    );
    let mut last_multiplex_caps: HashMap<(String, usize), MultiplexCapSnapshot> = HashMap::new();
    loop {
        let Some(strong) = shared.upgrade() else {
            return;
        };
        let elapsed = last_tick.elapsed().as_secs_f64().max(0.1);
        last_tick = Instant::now();

        let core_bytes = strong.speed.take_core_bytes();
        let plugin_now = strong.speed.plugin_transferred();
        let plugin_bytes = plugin_now.saturating_sub(prev_plugin_bytes);
        prev_plugin_bytes = plugin_now;
        let live_bps = strong.speed.sample_live_rates(elapsed);

        let keep_polling = match strong.settings() {
            Err(error) => {
                // 读取设置失败时绝不解除现有限速，保留各通道当前限速并每秒重试，同时上抛错误
                let reason = error.to_string();
                if last_error.as_deref() != Some(reason.as_str()) {
                    last_error = Some(reason.clone());
                    strong.events.send(Event::SpeedLimitUnavailable { reason });
                }
                true
            }
            Ok(settings) => {
                last_error = None;
                let effective = effective_limits(&settings);
                match effective.download_limit {
                    None => {
                        if strong.live_throttling_normal.swap(false, Ordering::Relaxed) {
                            strong.events.send(Event::ScheduleChanged);
                        }
                        strong.engine.set_speed_limit(None);
                        strong.bt.set_download_limit(None);
                        strong.speed.plugin_global().set(None);
                        let active_runners = strong.plugins.active_runners();
                        last_multiplex_caps.retain(|(pid, ptr), _| {
                            active_runners
                                .iter()
                                .any(|(id, r)| id == pid && Arc::as_ptr(r) as usize == *ptr)
                        });
                        for (pid, runner) in active_runners {
                            if !runner.is_multiplex() {
                                continue;
                            }
                            let key = (pid, Arc::as_ptr(&runner) as usize);
                            let target = (std::collections::BTreeMap::new(), None);
                            if last_multiplex_caps.get(&key) != Some(&target) {
                                last_multiplex_caps.insert(key, target);
                                strong.runtime.spawn(async move {
                                    runner.update_control(None, Some(None), None).await;
                                });
                            }
                        }
                        false
                    }
                    Some(limit) => {
                        // 不依赖 occupies_slot（start_now 绕过上限同样受全局限速），也不将走插件的 Web 误算为核心通道
                        let core_active = strong.speed.core_web_active()
                            || lock(&strong.running).iter().any(|(id, r)| {
                                r.control.is_core_download() && !strong.speed.is_live_active(*id)
                            });
                        let bt_active = strong.speed.bt_active()
                            || lock(&strong.running)
                                .values()
                                .any(|r| matches!(r.control, Control::Torrent { .. }));
                        let plugin_active = strong.speed.plugin_active();
                        let core_rate = (core_bytes as f64 / elapsed) as u64;
                        let bt_rate = strong.speed.bt_total_rate();
                        let plugin_rate = (plugin_bytes as f64 / elapsed) as u64;
                        let caps = speed::allocate_budgets(
                            limit.get(),
                            live_bps,
                            [core_active, bt_active, plugin_active],
                            [core_rate, bt_rate, plugin_rate],
                        );
                        let throttled = live_bps > 0
                            && live_bps >= limit.get()
                            && (core_active || bt_active || plugin_active);
                        if strong
                            .live_throttling_normal
                            .swap(throttled, Ordering::Relaxed)
                            != throttled
                        {
                            strong.events.send(Event::ScheduleChanged);
                        }
                        // hs-m3u8-core 引擎内部也会把直播流量计入 engine 桶；把 live_bps 补回 engine 上限避免双重扣减
                        let engine_cap = NonZeroU64::new(caps[0].get().saturating_add(live_bps))
                            .unwrap_or(caps[0]);
                        strong.engine.set_speed_limit(Some(engine_cap));
                        strong.bt.set_download_limit(Some(caps[1]));

                        let (by_plugin_slots, relay_count) =
                            strong.speed.active_plugin_slot_breakdown();
                        let multiplex_task_total: usize =
                            by_plugin_slots.values().flat_map(|m| m.values()).sum();
                        let total_plugin_tasks = relay_count + multiplex_task_total;
                        // 宿主和常驻插件进程各自执行限速，按在途任务数分摊同一个通道的额度。
                        let share = |count: usize| {
                            if total_plugin_tasks == 0 {
                                caps[2]
                            } else {
                                let bytes = caps[2].get().saturating_mul(count as u64)
                                    / total_plugin_tasks as u64;
                                NonZeroU64::new(bytes.max(1024)).expect("限速下限为 1 KiB/s")
                            }
                        };
                        strong
                            .speed
                            .plugin_global()
                            .set(Some(share(relay_count.max(1))));
                        let default_slot_cap = share(1).get();
                        let active_runners = strong.plugins.active_runners();
                        last_multiplex_caps.retain(|(pid, ptr), _| {
                            active_runners
                                .iter()
                                .any(|(id, r)| id == pid && Arc::as_ptr(r) as usize == *ptr)
                        });
                        for (pid, runner) in active_runners {
                            if !runner.is_multiplex() {
                                continue;
                            }
                            let mut slot_limits = std::collections::BTreeMap::new();
                            if let Some(slots) = by_plugin_slots.get(&pid)
                                && total_plugin_tasks > 0
                            {
                                for (slot_key, &slot_count) in slots {
                                    slot_limits
                                        .insert(slot_key.clone(), Some(share(slot_count).get()));
                                }
                            }
                            let key = (pid, Arc::as_ptr(&runner) as usize);
                            let snapshot = (slot_limits.clone(), Some(default_slot_cap));
                            if last_multiplex_caps.get(&key) != Some(&snapshot) {
                                last_multiplex_caps.insert(key, snapshot);
                                strong.runtime.spawn(async move {
                                    runner
                                        .update_slot_speed_limits(
                                            &slot_limits,
                                            Some(default_slot_cap),
                                        )
                                        .await;
                                });
                            }
                        }
                        true
                    }
                }
            }
        };
        let speed_mgr = strong.speed.clone();
        drop(strong);
        if keep_polling {
            tokio::select! {
                () = speed_mgr.notified() => {}
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        } else {
            speed_mgr.notified().await;
        }
    }
}

/// 定时开始、分时段规则边界切换与「全部完成后安全睡眠/关机」倒计时后台协程。
///
/// 全部定时与分时段判定均直接对比系统墙钟（Unix 秒 / 本地时区分钟），确保跨日、错过起点与系统休眠唤醒后
/// 立即补触发且按数据库 `scheduled_at` 原子清空，绝不重复启动。
async fn run_scheduler(shared: Weak<Shared>) {
    let mut last_effective: Option<crate::EffectiveLimits> = None;
    loop {
        let Some(strong) = shared.upgrade() else {
            return;
        };
        if strong.closed.load(Ordering::Relaxed) {
            return;
        }

        // 1. 触发已到点的单任务定时开始（墙钟比较，支持休眠唤醒补触发且原子清 scheduled_at 防重入）
        if strong.has_scheduled_tasks.load(Ordering::Acquire) {
            let now_secs = jiff::Timestamp::now().as_second();
            let due_ids = {
                let mut store = lock(&strong.store);
                match store.transaction() {
                    Ok(tx) => {
                        let due = store::due_scheduled_task_ids(&tx, now_secs).unwrap_or_default();
                        let remaining: i64 = tx
                            .query_row(
                                "SELECT COUNT(1) FROM task WHERE status IN ('paused', 'queued') AND scheduled_at IS NOT NULL",
                                [],
                                |row| row.get(0),
                            )
                            .unwrap_or(1);
                        let due_len = due.len() as i64;
                        // 在持有 store 锁期间清零标记，避免覆盖并发 set_task_schedule 写入的 true
                        if due.is_empty() && remaining <= due_len {
                            strong.has_scheduled_tasks.store(false, Ordering::Release);
                        }
                        due
                    }
                    Err(_) => Vec::new(),
                }
            };
            for id in due_ids {
                let mut store = lock(&strong.store);
                if strong.closed.load(Ordering::Relaxed) {
                    return;
                }
                // resume_in 内部会原子清空 scheduled_at 并按生效并发上限入队或启动；
                // 若启动失败，立即清空 scheduled_at 并标为 Failed，防止每秒无限重试死循环。
                if let Err(error) = strong.resume_in(&mut store, id, Run::Resume, false) {
                    match error {
                        Error::Closed | Error::Store(_) => break,
                        Error::Running(_) | Error::Discarding(_) => continue,
                        other => {
                            let failure = match &other {
                                Error::Core(core) => Failure::of(core),
                                Error::NotLoggedIn => Failure {
                                    kind: crate::FailureKind::CloudLogin,
                                    message: other.to_string(),
                                    detail: None,
                                },
                                Error::NoWorkDir(_) => Failure {
                                    kind: crate::FailureKind::Unrecoverable,
                                    message: other.to_string(),
                                    detail: None,
                                },
                                _ => Failure {
                                    kind: crate::FailureKind::Other,
                                    message: other.to_string(),
                                    detail: None,
                                },
                            };
                            let status = Status::Failed(failure);
                            if let Ok(Some(task)) = strong.write_in(&mut store, |tx| {
                                store::set_task_scheduled_at(tx, id, None)?;
                                store::set_status(tx, id, &status)?;
                                store::get(tx, id)
                            }) {
                                strong.events.send(Event::Changed {
                                    task: Box::new(task),
                                });
                                strong.events.send(Event::Ended {
                                    id,
                                    status,
                                    result: None,
                                    total: None,
                                    recording: None,
                                    leftovers: Vec::new(),
                                    unsaved: None,
                                });
                            }
                        }
                    }
                }
            }
        }

        // 2. 检查分时段并发上限与全局限速是否跨越规则边界
        if let Ok(settings) = strong.settings() {
            let current = effective_limits(&settings);
            let changed = last_effective.as_ref().is_some_and(|prev| prev != &current);
            last_effective = Some(current);
            if changed {
                strong.speed.notify();
                strong.drain_queue();
                strong.events.send(Event::ScheduleChanged);
            }
        }

        // 3. 评估「全部必选任务完成后睡眠/关机」安全门禁与 60 秒单调时钟可取消倒计时
        let (saw_done, saw_fail_or_wait, new_checksum_failures) =
            strong.events.take_after_queue_signals();
        let action_enabled = lock(&strong.after_queue).action != crate::AfterQueueAction::None;
        if action_enabled {
            let snapshot_res = {
                let mut store = lock(&strong.store);
                store.transaction().and_then(|tx| {
                    let tasks = store::list(&tx)?;
                    let active_transcodes =
                        crate::transcode_store::count_active_transcode_jobs(&tx)?;
                    let active_pipelines = crate::postprocess_store::count_active_jobs(&tx)?;
                    let active_reservations =
                        crate::transcode_store::count_active_live_reservations(&tx)?;
                    Ok((
                        tasks,
                        active_transcodes + active_pipelines,
                        active_reservations,
                    ))
                })
            };
            let mut emit_state: Option<crate::AfterQueueState> = None;
            let mut trigger_action: Option<crate::AfterQueueAction> = None;
            match snapshot_res {
                Err(_) => {
                    // 读库失败绝不以空列表替代真实状态；若正在倒计时则中止倒计时等待恢复
                    let mut aq = lock(&strong.after_queue);
                    if saw_done {
                        aq.completed_any = true;
                    }
                    if saw_fail_or_wait {
                        aq.had_failure_or_wait = true;
                    }
                    aq.checksum_failures =
                        aq.checksum_failures.saturating_add(new_checksum_failures);
                    if aq.clear_countdown() {
                        emit_state = Some(aq.snapshot());
                    }
                }
                Ok((tasks, active_transcodes, active_reservations)) => {
                    let active_post_processing = lock(&strong.checksums).len()
                        + active_transcodes
                        + strong.postprocess.pending_enqueue_count()
                        + active_reservations;
                    let now = Instant::now();
                    let mut aq = lock(&strong.after_queue);
                    if aq.action != crate::AfterQueueAction::None {
                        if saw_done {
                            aq.completed_any = true;
                        }
                        if saw_fail_or_wait {
                            aq.had_failure_or_wait = true;
                        }
                        aq.checksum_failures =
                            aq.checksum_failures.saturating_add(new_checksum_failures);
                        match crate::evaluate_after_queue_gate(
                            aq.action,
                            aq.completed_any,
                            aq.had_failure_or_wait,
                            &tasks,
                            active_post_processing,
                            aq.checksum_failures,
                        ) {
                            crate::AfterQueueGate::Pending => {
                                if aq.clear_countdown() {
                                    emit_state = Some(aq.snapshot());
                                }
                            }
                            crate::AfterQueueGate::Blocked(reasons) => {
                                aq.action = crate::AfterQueueAction::None;
                                aq.completed_any = false;
                                aq.had_failure_or_wait = false;
                                aq.checksum_failures = 0;
                                aq.countdown_deadline = None;
                                aq.countdown_secs = None;
                                aq.blocked_reasons = reasons;
                                emit_state = Some(aq.snapshot());
                            }
                            crate::AfterQueueGate::Ready => {
                                let deadline = *aq.countdown_deadline.get_or_insert_with(|| {
                                    now + Duration::from_secs(u64::from(
                                        crate::DEFAULT_POWER_COUNTDOWN_SECS,
                                    ))
                                });
                                let remaining = deadline.saturating_duration_since(now);
                                if remaining.is_zero() {
                                    let fire = aq.action;
                                    aq.action = crate::AfterQueueAction::None;
                                    aq.completed_any = false;
                                    aq.had_failure_or_wait = false;
                                    aq.checksum_failures = 0;
                                    aq.countdown_deadline = None;
                                    aq.countdown_secs = None;
                                    aq.blocked_reasons.clear();
                                    emit_state = Some(aq.snapshot());
                                    trigger_action = Some(fire);
                                } else {
                                    let secs = (remaining.as_secs()
                                        + u64::from(remaining.subsec_nanos() > 0))
                                    .min(u64::from(crate::DEFAULT_POWER_COUNTDOWN_SECS))
                                        as u32;
                                    if aq.countdown_secs != Some(secs) {
                                        aq.countdown_secs = Some(secs);
                                        emit_state = Some(aq.snapshot());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some(state) = emit_state {
                strong.events.send(Event::AfterQueueChanged { state });
            }
            if let Some(action) = trigger_action {
                strong.events.send(Event::AfterQueueTriggered { action });
            }
        }

        // 4. 巡检直播预约（到点转探活、检测到开播自动建单开录、定时分段保存与到达结束时间优雅停录）
        transcode::poll_live_reservations(&strong).await;

        let wake = strong.schedule_wake.clone();
        drop(strong);
        tokio::select! {
            () = wake.notified() => {}
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
}

/// 新建 BT 任务的草稿（种类为 [`DraftKind::Torrent`]）里续传数据 `resume` 的种子信息；草稿要没有请求头（`no_headers`）、
/// `wanted` 至少选了一个文件且都是种子里的，不然报 [`Error::InvalidInput`]。
fn torrent_draft(no_headers: bool, resume: &[u8], wanted: &[i32]) -> Result<TorrentInfo, Error> {
    if !no_headers {
        return Err(Error::InvalidInput("BT 任务没有请求头".to_owned()));
    }
    let info = TorrentInfo::of(resume)?;
    if wanted.is_empty() {
        return Err(Error::InvalidInput("至少要选一个文件".to_owned()));
    }
    if let Some(index) = wanted
        .iter()
        .find(|index| !info.files.iter().any(|file| file.index == **index))
    {
        return Err(Error::InvalidInput(format!(
            "种子里没有序号为 {index} 的文件"
        )));
    }
    Ok(info)
}

/// 从 BT 种子文件列表中挑选要边下边播的文件：指定了 `file_index` 时精确匹配并校验已选中；
/// 未指定时优先挑已选中的最大音视频文件，其次挑已选中的最大非空文件。
fn pick_stream_torrent_file(
    files: &[crate::TorrentFile],
    file_index: Option<i32>,
) -> Result<&crate::TorrentFile, Error> {
    if let Some(index) = file_index {
        let found = files
            .iter()
            .find(|f| f.index == index)
            .ok_or_else(|| Error::InvalidInput(format!("种子中不存在序号为 {index} 的文件")))?;
        if !found.wanted {
            return Err(Error::InvalidInput(
                "该文件未勾选下载，无法边下边播".to_owned(),
            ));
        }
        if found.size == 0 {
            return Err(Error::InvalidInput("空文件无法边下边播".to_owned()));
        }
        return Ok(found);
    }
    let media = files
        .iter()
        .filter(|f| f.wanted && f.size > 0 && crate::stream::is_streamable_media(&f.path))
        .max_by_key(|f| f.size);
    if let Some(found) = media {
        return Ok(found);
    }
    files
        .iter()
        .filter(|f| f.wanted && f.size > 0)
        .max_by_key(|f| f.size)
        .ok_or_else(|| Error::InvalidInput("没有可边下边播的已选文件".to_owned()))
}

/// BT 任务的保存目录：内容的根所在的目录。
fn torrent_folder(spec: &TorrentSpec) -> PathBuf {
    spec.root
        .parent()
        .expect("内容的根是以文件名结尾的绝对路径")
        .to_path_buf()
}

/// 转发进度时看到的。
struct Forwarded {
    /// 最后知道的点播总片数
    total: Option<usize>,
    /// 见过录制阶段
    recorded: bool,
    recording: crate::RecordingRun,
}

/// 转发 HLS 任务 `id` 的进度，同时记下点播的总片数，直到 `done` 取消或进度不再更新；`total` 为开始时知道的总片数。
async fn forward_hls(
    shared: Arc<Shared>,
    id: TaskId,
    control: JobControl,
    total: Option<usize>,
    recording: crate::RecordingRun,
    done: CancellationToken,
) -> Forwarded {
    let mut seen = Forwarded {
        total,
        recording,
        recorded: false,
    };
    let mut last_received = 0u64;
    let mut in_recording = false;
    throttled(control.progress(), done, |snapshot: Progress| {
        let delta = snapshot.received.saturating_sub(last_received);
        last_received = snapshot.received;
        seen.recording.observe(&snapshot);
        if snapshot.stage == JobStage::Recording {
            seen.recorded = true;
            in_recording = true;
            shared.speed.record_live_bytes(id, delta);
        } else {
            if in_recording {
                in_recording = false;
                shared.speed.clear_live_rate(id);
                shared.speed.notify();
            }
            shared.speed.record_core_bytes(delta);
        }
        // 点播的总片数在下载开始时就定了；直播与准备阶段不记
        let count = snapshot.segments.total;
        if snapshot.stage == JobStage::Downloading && count > 0 && seen.total != Some(count) {
            seen.total = Some(count);
            if let Err(error) = shared.write(|tx| store::set_total(tx, id, count)) {
                // 停下时随结束状态再写一次
                shared.events.send(Event::TotalUnsaved {
                    id,
                    error: error.to_string(),
                });
            }
        }
        shared.events.send(Event::Progress {
            id,
            progress: Box::new(snapshot),
        });
    })
    .await;
    seen
}

/// 进度每变一次把快照交给 `each`，两次之间至少隔 [`PROGRESS_INTERVAL`]，直到 `done` 取消或进度不再更新。
async fn throttled<P: Clone>(
    mut progress: watch::Receiver<P>,
    done: CancellationToken,
    mut each: impl FnMut(P),
) {
    loop {
        match done.run_until_cancelled(progress.changed()).await {
            Some(Ok(())) => {}
            None | Some(Err(_)) => return,
        }
        each(progress.borrow_and_update().clone());
        if done
            .run_until_cancelled(tokio::time::sleep(PROGRESS_INTERVAL))
            .await
            .is_none()
        {
            return;
        }
    }
}

/// 在运行时的阻塞线程上取名（`choose` 要查保存目录 `folder` 里的名字，网络盘上可能慢），[`NAMING_TIMEOUT`] 内取不完
/// 报 [`Error::TimedOut`]。
async fn named<T: Send + 'static>(
    folder: &Path,
    choose: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::time::timeout(NAMING_TIMEOUT, tokio::task::spawn_blocking(choose))
        .await
        .map_err(|_| Error::TimedOut {
            action: crate::TimeoutAction::CheckFolder(folder.to_owned()),
            after: NAMING_TIMEOUT,
        })?
        .expect("取名不会 panic，运行时关闭时本任务也一起丢弃")
}

/// 输出写出的路径包括合并文件、本地 HLS 目录和另存的字幕。
fn written(output: &Output) -> Vec<PathBuf> {
    output
        .merged
        .iter()
        .map(|file| file.path.clone())
        .chain(output.hls.clone())
        .chain(output.subtitle_files.iter().map(|file| file.path.clone()))
        .collect()
}

struct DoneFileTargets {
    files: Vec<PathBuf>,
    hls_dirs: Vec<PathBuf>,
    torrent: Option<(String, Vec<u8>, PathBuf)>,
    cloud: Option<(PathBuf, Vec<crate::CloudFile>)>,
}

fn remove_single_managed_file(path: &Path) -> Result<(), String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("无法检查 {}：{err}", path.display())),
    };
    if meta.file_type().is_dir() {
        return Err(format!("{} 是目录而非文件，拒绝删除", path.display()));
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("删除 {} 失败：{err}", path.display())),
    }
}

fn is_hls_media_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "index.m3u8"
        || lower == ".ds_store"
        || lower == "thumbs.db"
        || lower == "desktop.ini"
        || lower.ends_with(".m3u8")
        || lower.ends_with(".ts")
        || lower.ends_with(".m4s")
        || lower.ends_with(".mp4")
        || lower.ends_with(".aac")
        || lower.ends_with(".mp3")
        || lower.ends_with(".ac3")
        || lower.ends_with(".eac3")
        || lower.ends_with(".vtt")
        || lower.ends_with(".ttml")
        || lower.ends_with(".xml")
}

/// 仅安全清理本地 HLS 输出目录中的受管清单、数字轨道子目录及分片，绝不跟随符号链接或误删无关文件。
fn remove_managed_hls_dir(dir: &Path) -> Result<(), String> {
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("无法检查 {}：{err}", dir.display())),
    };
    if meta.file_type().is_symlink() || meta.is_file() {
        return std::fs::remove_file(dir)
            .map_err(|err| format!("删除 {} 失败：{err}", dir.display()));
    }
    let entries =
        std::fs::read_dir(dir).map_err(|err| format!("无法读取 {}：{err}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("读取 {} 失败：{err}", dir.display()))?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let child_meta = std::fs::symlink_metadata(&path)
            .map_err(|err| format!("无法检查 {}：{err}", path.display()))?;
        if child_meta.file_type().is_dir()
            && !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_digit())
        {
            let sub_entries = std::fs::read_dir(&path)
                .map_err(|err| format!("无法读取 {}：{err}", path.display()))?;
            for sub in sub_entries {
                let sub = sub.map_err(|err| format!("读取 {} 失败：{err}", path.display()))?;
                let sub_path = sub.path();
                let sub_name = sub.file_name();
                let sub_meta = std::fs::symlink_metadata(&sub_path)
                    .map_err(|err| format!("无法检查 {}：{err}", sub_path.display()))?;
                if !sub_meta.file_type().is_dir() && is_hls_media_file(&sub_name.to_string_lossy())
                {
                    remove_single_managed_file(&sub_path)?;
                }
            }
            if let Err(err) = std::fs::remove_dir(&path) {
                return Err(format!("删除轨道目录 {} 失败：{err}", path.display()));
            }
        } else if !child_meta.file_type().is_dir() && is_hls_media_file(&name) {
            remove_single_managed_file(&path)?;
        }
    }
    std::fs::remove_dir(dir)
        .map_err(|err| format!("删除本地 HLS 目录 {} 失败：{err}", dir.display()))
}

async fn delete_done_file_targets(
    shared: &Arc<Shared>,
    id: TaskId,
    targets: DoneFileTargets,
) -> Result<(), Error> {
    if let Some((info_hash, resume, root)) = targets.torrent {
        let engine = shared.bt_engine()?;
        torrent::delete(engine, &info_hash, &resume, &root)
            .await
            .map_err(|cause| Error::ContentLeft {
                id,
                cause: Box::new(cause),
            })?;
    }
    if let Some((root, cloud_files)) = targets.cloud {
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let root_meta = match std::fs::symlink_metadata(&root) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) => return Err(format!("无法检查 {}：{err}", root.display())),
            };
            if root_meta.file_type().is_symlink() {
                return remove_single_managed_file(&root);
            }
            if !root_meta.is_dir() {
                return remove_single_managed_file(&root);
            }
            for file in cloud_files.iter().filter(|f| f.fetched) {
                let mut current = root.clone();
                let mut parent_is_symlink = false;
                if let Some(rel_parent) = Path::new(&file.path).parent() {
                    for comp in rel_parent.components() {
                        current.push(comp);
                        match std::fs::symlink_metadata(&current) {
                            Ok(meta) if meta.file_type().is_symlink() => {
                                parent_is_symlink = true;
                                break;
                            }
                            Ok(_) => {}
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                            Err(err) => {
                                return Err(format!("无法检查 {}：{err}", current.display()));
                            }
                        }
                    }
                }
                if parent_is_symlink {
                    return Err(format!(
                        "{} 经过符号链接目录，拒绝删除",
                        cloud::output_of(&root, &file.path).display()
                    ));
                }
                let path = cloud::output_of(&root, &file.path);
                remove_single_managed_file(&path)?;
            }
            let mut dirs: Vec<PathBuf> = cloud_files
                .iter()
                .filter(|f| f.fetched && !f.path.is_empty())
                .flat_map(|f| {
                    let path = cloud::output_of(&root, &f.path);
                    let mut ancestors = Vec::new();
                    let mut current = path.parent();
                    while let Some(dir) = current {
                        if dir == root {
                            break;
                        }
                        ancestors.push(dir.to_path_buf());
                        current = dir.parent();
                    }
                    ancestors
                })
                .collect();
            dirs.sort_by(|a, b| {
                b.components()
                    .count()
                    .cmp(&a.components().count())
                    .then_with(|| a.cmp(b))
            });
            dirs.dedup();
            for dir in dirs {
                if std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.file_type().is_dir()) {
                    let _ = std::fs::remove_dir(&dir);
                }
            }
            if std::fs::symlink_metadata(&root).is_ok_and(|meta| meta.file_type().is_dir()) {
                let _ = std::fs::remove_dir(&root);
            }
            Ok(())
        })
        .await
        .expect("删除云离线受管文件不会 panic")
        .map_err(|reason| Error::ContentLeft {
            id,
            cause: Box::new(Error::InvalidInput(reason)),
        })?;
    }
    let files = targets.files;
    let hls_dirs = targets.hls_dirs;
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        for path in &files {
            remove_single_managed_file(path)?;
        }
        for dir in &hls_dirs {
            remove_managed_hls_dir(dir)?;
        }
        Ok(())
    })
    .await
    .expect("删除受管输出文件不会 panic")
    .map_err(|reason| Error::ContentLeft {
        id,
        cause: Box::new(Error::InvalidInput(reason)),
    })
}

fn unused_items_from(report: &hs_m3u8_core::remux::MediaReport) -> Vec<crate::UnpreservedItem> {
    report
        .unused
        .iter()
        .map(|u| crate::UnpreservedItem::UnusedStream {
            stream_kind: match u.shape {
                Shape::Video { .. } => "video".to_owned(),
                Shape::Audio { .. } => "audio".to_owned(),
                Shape::Subtitle { .. } => "subtitle".to_owned(),
            },
            codec: u.shape.codec().to_owned(),
            language: u.language.clone(),
        })
        .collect()
}

/// 完成时要记下的结果：合并文件里视频流的时长与宽高、封装核实明细与关联外挂字幕路径；纯音频时取音频流时长，都没有时时长取 `declared`。
async fn finished_result(
    hls: Option<&HlsSpec>,
    output: &Output,
    declared: Duration,
) -> Result<Finished, Failure> {
    // 转封装会移除传输流的包头并写入容器索引，分片总量不能代表合并文件的长度。
    let bytes = match &output.merged {
        Some(file) => {
            let meta = tokio::fs::symlink_metadata(&file.path)
                .await
                .map_err(|cause| {
                    Failure::of(&hs_m3u8_core::Error::Io {
                        action: "读取成品大小",
                        path: file.path.clone(),
                        cause,
                    })
                })?;
            if !meta.is_file() {
                return Err(Failure {
                    kind: crate::FailureKind::Disk,
                    message: format!("{} 不是普通文件", file.path.display()),
                    detail: None,
                });
            }
            meta.len()
        }
        None => output.bytes,
    };
    let video = output.merged.as_ref().and_then(|file| {
        file.report
            .streams
            .iter()
            .find_map(|stream| match stream.shape {
                Shape::Video {
                    codec,
                    width,
                    height,
                    ..
                } => Some((stream.duration, codec, (width, height))),
                Shape::Audio { .. } | Shape::Subtitle { .. } => None,
            })
    });
    let audio = output.merged.as_ref().and_then(|file| {
        file.report
            .streams
            .iter()
            .find_map(|stream| match stream.shape {
                Shape::Audio {
                    codec,
                    sample_rate,
                    channels,
                } => Some((stream.duration, codec, sample_rate, channels)),
                Shape::Video { .. } | Shape::Subtitle { .. } => None,
            })
    });
    let audio_only = hls.is_some_and(|spec| spec.audio_only);
    let audio_langs = hls
        .map(|spec| spec.preference.audio_languages())
        .unwrap_or_default();
    let audio_lang = audio_langs.first().cloned();
    let sub_langs = hls
        .map(|spec| spec.preference.subtitle_languages())
        .unwrap_or_default();
    let sub_lang = sub_langs.first().cloned();
    let has_sub_pref = hls.is_some_and(|spec| spec.preference.has_subtitles());

    let audio_tracks: Vec<crate::TrackOutcome> = output
        .merged
        .as_ref()
        .map(|file| {
            file.report
                .streams
                .iter()
                .filter_map(|stream| match stream.shape {
                    Shape::Audio {
                        codec,
                        sample_rate,
                        channels,
                    } => Some((codec, sample_rate, channels)),
                    Shape::Video { .. } | Shape::Subtitle { .. } => None,
                })
                .enumerate()
                .map(
                    |(idx, (codec, sample_rate, channels))| crate::TrackOutcome::Present {
                        codec: codec.to_owned(),
                        width: None,
                        height: None,
                        sample_rate: (sample_rate > 0).then_some(sample_rate),
                        channels: (channels > 0).then_some(channels),
                        language: audio_langs.get(idx).cloned(),
                    },
                )
                .collect()
        })
        .unwrap_or_default();

    let embedded_subs: Vec<(String, u64)> = output
        .merged
        .as_ref()
        .map(|file| {
            file.report
                .streams
                .iter()
                .filter_map(|stream| match stream.shape {
                    Shape::Subtitle { codec } => Some((codec.to_owned(), stream.discarded_cues)),
                    Shape::Video { .. } | Shape::Audio { .. } => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let clip = output.merged.as_ref().and_then(|file| {
        file.report.clip.map(|c| crate::ClipSummary {
            start_ms: u64::try_from(c.start.as_millis()).unwrap_or(u64::MAX),
            end_ms: c
                .end
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        })
    });

    let container = match &output.merged {
        Some(merged) => Some(match (merged.container, audio_only) {
            (hs_m3u8_core::remux::Container::Matroska, true) => "MKA".to_owned(),
            (hs_m3u8_core::remux::Container::Matroska, false) => "MKV".to_owned(),
            (hs_m3u8_core::remux::Container::Mp4, true) => "M4A".to_owned(),
            (hs_m3u8_core::remux::Container::Mp4, false) => "MP4".to_owned(),
        }),
        None => output.hls.as_ref().map(|_| "HLS".to_owned()),
    };
    let video_outcome = match (&output.merged, video) {
        (Some(_), Some((_, codec, (width, height)))) => crate::TrackOutcome::Present {
            codec: codec.to_owned(),
            width: (width > 0).then_some(width),
            height: (height > 0).then_some(height),
            sample_rate: None,
            channels: None,
            language: None,
        },
        (Some(_), None) => crate::TrackOutcome::Absent,
        (None, _) if audio_only => crate::TrackOutcome::Absent,
        (None, _) => crate::TrackOutcome::Unknown,
    };
    let audio_outcome = match (&output.merged, audio) {
        (Some(_), Some((_, codec, sample_rate, channels))) => crate::TrackOutcome::Present {
            codec: codec.to_owned(),
            width: None,
            height: None,
            sample_rate: (sample_rate > 0).then_some(sample_rate),
            channels: (channels > 0).then_some(channels),
            language: audio_lang,
        },
        (Some(_), None) => crate::TrackOutcome::Absent,
        (None, _) => crate::TrackOutcome::Unknown,
    };

    let embedded_sub = embedded_subs.first().cloned();
    let sidecar_files: Vec<PathBuf> = output
        .subtitle_files
        .iter()
        .map(|file| file.path.clone())
        .collect();
    let sidecar_cues: usize = output.subtitle_files.iter().map(|f| f.cues).sum();
    let sidecar_discarded: u64 = output.subtitle_files.iter().map(|f| f.discarded_cues).sum();
    let subtitle_count = embedded_subs.len().max(output.subtitle_files.len());
    let subtitle_tracks: Vec<crate::SubtitleOutcome> = (0..subtitle_count)
        .map(|idx| crate::SubtitleOutcome::Produced {
            embedded_codec: embedded_subs.get(idx).map(|(c, _)| c.clone()),
            sidecar_format: output.subtitle_files.get(idx).map(|_| "srt".to_owned()),
            language: sub_langs.get(idx).cloned(),
            cues: output.subtitle_files.get(idx).map(|f| f.cues),
        })
        .collect();
    let subtitle_outcome = if embedded_sub.is_some() || !sidecar_files.is_empty() {
        crate::SubtitleOutcome::Produced {
            embedded_codec: embedded_sub.as_ref().map(|(c, _)| c.clone()),
            sidecar_format: (!sidecar_files.is_empty()).then(|| "srt".to_owned()),
            language: sub_lang,
            cues: (!sidecar_files.is_empty()).then_some(sidecar_cues),
        }
    } else if output.merged.is_none() && output.hls.is_some() && has_sub_pref {
        crate::SubtitleOutcome::Produced {
            embedded_codec: Some("webvtt".to_owned()),
            sidecar_format: None,
            language: sub_lang,
            cues: None,
        }
    } else {
        crate::SubtitleOutcome::None
    };

    let mut unpreserved = output
        .merged
        .as_ref()
        .map_or_else(Vec::new, |file| unused_items_from(&file.report));
    let embedded_discarded: u64 = embedded_subs.iter().map(|(_, d)| *d).sum();
    let discarded_cues = embedded_discarded.max(sidecar_discarded);
    if discarded_cues > 0 {
        unpreserved.push(crate::UnpreservedItem::DiscardedCues {
            count: discarded_cues,
        });
    }
    let missing_segments: usize = output.missed.iter().map(|m| m.count()).sum();
    let live_tails: Vec<crate::LiveTailGap> = output
        .live
        .as_ref()
        .map(|live| {
            live.unrecorded_tails
                .iter()
                .map(|tail| crate::LiveTailGap {
                    session: tail.session,
                    track: tail.track,
                    at_ms: tail
                        .at
                        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                    cause: tail.cause.as_ref().map(|c| {
                        match c {
                            hs_m3u8_core::TailCause::Ended(_) => "ended",
                            hs_m3u8_core::TailCause::Failed(_) => "failed",
                            hs_m3u8_core::TailCause::Broken(_) => "broken",
                        }
                        .to_owned()
                    }),
                })
                .collect()
        })
        .unwrap_or_default();
    let unrecorded_subtitle_tails = live_tails.len();
    if output.live.is_some() {
        if missing_segments > 0 || unrecorded_subtitle_tails > 0 {
            unpreserved.push(crate::UnpreservedItem::LiveGap {
                missing_segments,
                unrecorded_subtitle_tails,
            });
        }
    } else if missing_segments > 0 {
        let unmergeable_count: usize = output
            .missed
            .iter()
            .filter(|m| matches!(m.reason, hs_m3u8_core::MissReason::Unmergeable))
            .map(|m| m.count())
            .sum();
        let other_missing = missing_segments.saturating_sub(unmergeable_count);
        if unmergeable_count > 0 {
            unpreserved.push(crate::UnpreservedItem::SkippedSegments {
                count: unmergeable_count,
                unmergeable: true,
            });
        }
        if other_missing > 0 {
            unpreserved.push(crate::UnpreservedItem::SkippedSegments {
                count: other_missing,
                unmergeable: false,
            });
        }
    }

    let media = crate::MediaSummary {
        container,
        video: video_outcome,
        audio: audio_outcome,
        audio_tracks,
        subtitle: subtitle_outcome,
        subtitle_tracks,
        clip,
        unpreserved,
        live_tails,
        live_segments: Vec::new(),
        sidecar_files,
    };

    Ok(Finished {
        duration: video
            .map(|(duration, _, _)| duration)
            .or_else(|| audio.map(|(duration, _, _, _)| duration))
            .or((declared > Duration::ZERO).then_some(declared)),
        bytes,
        segment_bytes: output.merged.is_none(),
        resolution: video
            .map(|(_, _, resolution)| resolution)
            .filter(|&(width, height)| width > 0 && height > 0),
        media: Some(Box::new(media)),
    })
}

/// 离线零网络流量探测已完成的可播放直链单文件（`Kind::File`），提取对称的 `Finished` 与 `MediaSummary`。
pub(crate) fn probe_playable_file_finished(path: &Path, bytes: u64) -> Finished {
    if !crate::is_playable_media(path) {
        return Finished::files(bytes);
    }
    let Ok(probe) = solen_toolbox::probe_media(path) else {
        return Finished::files(bytes);
    };
    let duration = probe
        .duration_us
        .filter(|&us| us > 0)
        .map(|us| Duration::from_micros(us as u64));
    let ext_lower = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let fmt_lower = probe.container.to_ascii_lowercase();
    let container = match ext_lower.as_deref() {
        Some("m4a") if fmt_lower.contains("mp4") || fmt_lower.contains("mov") => "M4A".to_owned(),
        Some("m4v") if fmt_lower.contains("mp4") || fmt_lower.contains("mov") => "M4V".to_owned(),
        Some("mov") if fmt_lower.contains("mov") => "MOV".to_owned(),
        Some("3gp") if fmt_lower.contains("3gp") => "3GP".to_owned(),
        Some("webm") if fmt_lower.contains("webm") || fmt_lower.contains("matroska") => {
            "WebM".to_owned()
        }
        Some("mka") if fmt_lower.contains("matroska") => "MKA".to_owned(),
        Some("opus") if fmt_lower.contains("ogg") || fmt_lower.contains("opus") => {
            "Opus".to_owned()
        }
        _ if fmt_lower.contains("mp4") => "MP4".to_owned(),
        _ if fmt_lower.contains("webm") && !fmt_lower.contains("matroska") => "WebM".to_owned(),
        _ if fmt_lower.contains("matroska") => "MKV".to_owned(),
        _ if fmt_lower == "flv" => "FLV".to_owned(),
        _ if fmt_lower.contains("mpegts") => "MPEG-TS".to_owned(),
        _ if fmt_lower == "mp3" => "MP3".to_owned(),
        _ if fmt_lower == "flac" => "FLAC".to_owned(),
        _ if fmt_lower == "aac" => "AAC".to_owned(),
        _ if fmt_lower == "wav" => "WAV".to_owned(),
        _ if fmt_lower == "ogg" => "OGG".to_owned(),
        _ if fmt_lower == "avi" => "AVI".to_owned(),
        _ => ext_lower
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                probe
                    .container
                    .split(',')
                    .next()
                    .unwrap_or(&probe.container)
                    .to_owned()
            })
            .to_ascii_uppercase(),
    };
    let mut resolution = None;
    let video = probe
        .tracks
        .iter()
        .find(|t| t.kind == solen_toolbox::StreamKind::Video && !t.is_attached_pic)
        .map_or(crate::TrackOutcome::Absent, |v| {
            if let (Some(w), Some(h)) = (v.width, v.height)
                && w > 0
                && h > 0
            {
                resolution = Some((w, h));
            }
            crate::TrackOutcome::Present {
                codec: v.codec.clone(),
                width: v.width,
                height: v.height,
                sample_rate: None,
                channels: None,
                language: v.language.clone(),
            }
        });
    let audio_tracks: Vec<crate::TrackOutcome> = probe
        .tracks
        .iter()
        .filter(|t| t.kind == solen_toolbox::StreamKind::Audio)
        .map(|a| crate::TrackOutcome::Present {
            codec: a.codec.clone(),
            width: None,
            height: None,
            sample_rate: a.sample_rate,
            channels: a.channels,
            language: a.language.clone(),
        })
        .collect();
    let audio = audio_tracks
        .first()
        .cloned()
        .unwrap_or(crate::TrackOutcome::Absent);
    let subtitle_tracks: Vec<crate::SubtitleOutcome> = probe
        .tracks
        .iter()
        .filter(|t| t.kind == solen_toolbox::StreamKind::Subtitle)
        .map(|s| crate::SubtitleOutcome::Produced {
            embedded_codec: Some(s.codec.clone()),
            sidecar_format: None,
            language: s.language.clone(),
            cues: None,
        })
        .collect();
    let subtitle = subtitle_tracks
        .first()
        .cloned()
        .unwrap_or(crate::SubtitleOutcome::None);
    let media = crate::MediaSummary {
        container: Some(container),
        video,
        audio,
        audio_tracks,
        subtitle,
        subtitle_tracks,
        ..Default::default()
    };
    Finished {
        duration,
        bytes,
        segment_bytes: false,
        resolution,
        media: Some(Box::new(media)),
    }
}

/// 切换输出和继续下载是两个独立操作。切换后 MP4 封装失败的任务可直接继续，其他失败原因仍然有效。
fn clear_mp4_failure(tx: &Transaction<'_>, mut task: Task) -> Result<Task, Error> {
    if matches!(&task.status, Status::Failed(f) if f.kind == crate::FailureKind::Mp4Unsupported) {
        task.status = Status::Paused;
        store::set_status(tx, task.id, &task.status)?;
    }
    Ok(task)
}

fn save_ending(tx: &Transaction<'_>, id: TaskId, ending: &Ending) -> Result<(), Error> {
    store::set_status_with_wait(tx, id, &ending.status, ending.account_wait.as_ref())?;
    if ending.status == Status::Done {
        store::clear_page_tracks(tx, id)?;
    }
    store::add_run(tx, id, ending.ran, ending.finished_at)?;
    if let Some(recording) = &ending.recording {
        store::set_recording(tx, id, recording)?;
    }
    if let Some(flv_segments) = &ending.flv_segments {
        match store::set_flv_segments(tx, id, flv_segments) {
            Ok(()) | Err(Error::NotFound(_)) => {}
            Err(err) => return Err(err),
        }
    }
    if let Some(result) = &ending.result {
        store::set_result(tx, id, result)?;
    }
    if let Some(total) = ending.total {
        store::set_total(tx, id, total)?;
    }
    if let Some(resume) = &ending.resume {
        store::set_torrent_resume(tx, id, resume)?;
    }
    if let Some(seeding) = ending.seeding {
        store::set_seeding_task(tx, id, seeding)?;
    }
    if let Some(bytes) = ending.web_saved_bytes {
        match store::set_web_saved_bytes(tx, id, bytes) {
            Ok(()) | Err(Error::NotFound(_)) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// 照 HLS 任务建请求，经代理 `proxy`（设置里的）：任务目录照 [`Task::work_dir`] 指定，没有时报 [`Error::NoWorkDir`]；
/// 不是直播时不开录制，来源是直播就报 [`hs_m3u8_core::Error::LiveNotEnabled`]。不是 HLS 任务时报 [`Error::NotHls`]。
fn request(
    task: &Task,
    proxy: Proxy,
    headers: &[(String, String)],
    max_requests: NonZeroUsize,
) -> Result<JobRequest, Error> {
    let hls = task.spec.hls().ok_or(Error::NotHls(task.id))?;
    let mut source = Source::new(task.spec.url.clone());
    source.preference = Preference::from(&hls.preference);
    source.http.headers = headers.to_vec();
    source.http.proxy = proxy;
    let mut request = JobRequest::new(source, output_options(task)?);
    request.concurrency = JobRequest::DEFAULT_CONCURRENCY.min(max_requests);
    request.audio_only = hls.audio_only;
    request.clip = hls.clip.map(Into::into);
    if hls.live {
        request.live = Some(hls.live_options.to_core_options());
    } else {
        request.live = None;
        request.speed_limit = task.speed_limit;
    }
    Ok(request)
}

/// 照文件任务建请求，经代理 `proxy`（设置里的）：任务目录照 [`Task::work_dir`] 指定，没有时报 [`Error::NoWorkDir`]；
/// 第一次下载按新建前认出的核对（见 [`hs_m3u8_core::Expected`]）。
fn file_request(
    task: &Task,
    file: &FileSpec,
    proxy: Proxy,
    headers: &[(String, String)],
) -> Result<FileRequest, Error> {
    let mut source = Source::new(task.spec.url.clone());
    source.http.headers = headers.to_vec();
    source.http.proxy = proxy;
    let mut output = FileOutputOptions::new(file.path.clone());
    output.work_dir = Some(task.work_dir.clone().ok_or(Error::NoWorkDir(task.id))?);
    output.overwrite = task.overwrite;
    let mut request = FileRequest::new(source, output);
    request.chunk_size = file.chunk_size;
    request.expected = Some((&file.expected).into());
    request.speed_limit = task.speed_limit;
    Ok(request)
}

/// HLS 任务的输出选项：任务目录照 [`Task::work_dir`] 指定，没有时报 [`Error::NoWorkDir`]；不是 HLS 任务时报
/// [`Error::NotHls`]。
fn output_options(task: &Task) -> Result<OutputOptions, Error> {
    let hls = task.spec.hls().ok_or(Error::NotHls(task.id))?;
    let mut options = hls.output.options();
    options.work_dir = Some(task.work_dir.clone().ok_or(Error::NoWorkDir(task.id))?);
    options.overwrite = task.overwrite;
    if hls.preference.has_subtitles() && options.target.file().is_some() {
        options.subtitles = match hls.subtitles {
            crate::SubtitleDelivery::Embed => hs_m3u8_core::SubtitleOutput {
                embed: true,
                files: None,
            },
            crate::SubtitleDelivery::SidecarSrt => hs_m3u8_core::SubtitleOutput {
                embed: false,
                files: Some(hs_m3u8_core::SubtitleFileFormat::Srt),
            },
            crate::SubtitleDelivery::Both => hs_m3u8_core::SubtitleOutput {
                embed: true,
                files: Some(hs_m3u8_core::SubtitleFileFormat::Srt),
            },
        };
    }
    Ok(options)
}

/// `apply_unsaved` 写进事务、待提交后从内存待补写表清理的条目。
#[derive(Default)]
pub(super) struct AppliedUnsaved {
    endings: Vec<(TaskId, Ending)>,
    checksums: Vec<(TaskId, crate::Checksums)>,
}

/// 停着的任务再运行一次的方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Run {
    /// 照新建时的请求续传、续录
    Resume,
    /// 不联网，只把已录的直播写成输出
    WriteRecorded,
    /// 先安装或重装解析它的插件，再续传（定下的网页视频任务）
    InstallPlugin,
}

/// 对批次子任务的默认基础名 `base` 应用单条自定义名或批次命名模板（保留文件/网页视频/单文件种子的原有扩展名）。
fn format_batch_base(
    base: &str,
    draft: &Draft,
    info: Option<&TorrentInfo>,
    rule: &crate::BatchTaskRule,
) -> String {
    let source_url = draft.source_page.as_ref().unwrap_or(&draft.url);
    match &draft.kind {
        DraftKind::Hls { .. } | DraftKind::FlvLive { .. } => rule.format_title(base, source_url),
        DraftKind::Web(web) => {
            let suffix = format!(".{}", web.ext);
            let stem = strip_ascii_suffix_ignore_case(base, &suffix);
            let formatted = rule.format_title(stem, source_url);
            let formatted_stem = strip_ascii_suffix_ignore_case(&formatted, &suffix);
            format!("{formatted_stem}.{}", web.ext)
        }
        DraftKind::File { .. } => format_filename_with_rule(base, source_url, rule),
        DraftKind::Torrent { .. } => {
            if info.is_some_and(TorrentInfo::single_file) {
                format_filename_with_rule(base, source_url, rule)
            } else {
                rule.format_title(base, source_url)
            }
        }
        DraftKind::Cloud { .. } => rule.format_title(base, source_url),
    }
}

pub(super) fn format_filename_with_rule(
    name: &str,
    url: &Url,
    rule: &crate::BatchTaskRule,
) -> String {
    let (stem, extension) = naming::split_output_name(name);
    let Some(ext) = extension.filter(|ext| ext.len() <= 10 && ext.is_ascii()) else {
        return rule.format_title(name, url);
    };
    let formatted = rule.format_title(stem, url);
    let suffix = format!(".{ext}");
    if formatted.len() > suffix.len()
        && formatted.is_char_boundary(formatted.len() - suffix.len())
        && formatted[formatted.len() - suffix.len()..].eq_ignore_ascii_case(&suffix)
    {
        formatted
    } else {
        format!("{formatted}.{ext}")
    }
}

/// 去掉相同后缀，ASCII 字母忽略大小写。
fn strip_ascii_suffix_ignore_case<'a>(s: &'a str, suffix: &str) -> &'a str {
    let at = s.len().saturating_sub(suffix.len());
    if s.get(at..)
        .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
    {
        &s[..at]
    } else {
        s
    }
}

/// 更新安装包下载的显式工作目录路径。
fn update_work_dir(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.hsdl"))
}

/// 清理更新下载目录中的残留安装包与 `.hsdl` 续传工作目录，避免验签失败或换源时复用脏字节。
fn remove_partial_update_files(dir: &Path, name: &str) {
    let path = dir.join(name);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir_all(update_work_dir(dir, name));
    // 兼容清理早期未显式指定 work_dir 时基于去扩展名生成的 `<stem>.hsdl` 目录
    if let Some(stem) = Path::new(name).file_stem() {
        let mut legacy = stem.to_os_string();
        legacy.push(".hsdl");
        let _ = std::fs::remove_dir_all(dir.join(legacy));
    }
}

struct UpdateTransfer<'a> {
    engine: &'a hs_m3u8_core::Engine,
    proxy: &'a Proxy,
    url: &'a Url,
    dir: &'a Path,
    name: &'a str,
    key: &'a minisign_verify::PublicKey,
    signature: &'a minisign_verify::Signature,
    progress: &'a watch::Sender<u64>,
}

/// 从指定候选地址下载安装包并在阻塞线程强制执行 `minisign` 流式验签。
async fn download_and_verify_update(transfer: UpdateTransfer<'_>) -> Result<PathBuf, Error> {
    let path = transfer.dir.join(transfer.name);
    let mut output = FileOutputOptions::new(path.clone());
    output.overwrite = true;
    output.work_dir = Some(update_work_dir(transfer.dir, transfer.name));
    let mut source = Source::new(transfer.url.clone());
    source.http.proxy = transfer.proxy.clone();
    let failed =
        |error: hs_m3u8_core::Error| Error::Update(format!("下载不了 {}：{error}", transfer.name));
    let job = transfer
        .engine
        .start_file(FileRequest::new(source, output))
        .map_err(failed)?;
    let mut bytes = job.control().progress();
    let waiting = job.wait();
    tokio::pin!(waiting);
    let downloaded = loop {
        tokio::select! {
            result = &mut waiting => break result.map_err(failed)?,
            Ok(()) = bytes.changed() => {
                transfer.progress.send_replace(bytes.borrow_and_update().bytes);
            }
        }
    };
    // 下完与最后一次进度同时到时上面可能先选了下完
    transfer.progress.send_replace(downloaded.bytes);
    let checked = downloaded.path.clone();
    let key = transfer.key.clone();
    let signature = transfer.signature.clone();
    tokio::task::spawn_blocking(move || {
        let verified = update::verify(&checked, &key, &signature);
        if verified.is_err() {
            let _gone = std::fs::remove_file(&checked);
        }
        verified
    })
    .await
    .expect("验签名不会 panic，运行时关闭时本任务也一起丢弃")?;
    Ok(downloaded.path)
}

/// 加锁；持锁期间只做内存与 SQLite 的读写，不会 panic，锁中毒即不变量被破坏。
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("持锁期间不会 panic")
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        TORRENT_STALL_RATE_BPS, TorrentSlotAction, TorrentSlotTracker,
        strip_ascii_suffix_ignore_case,
    };
    use crate::{TorrentPhase, TorrentProgress};

    fn sample_progress(phase: TorrentPhase, peers: u32, download_rate: u64) -> TorrentProgress {
        TorrentProgress {
            phase,
            wanted: 1000,
            done: 0,
            received: 0,
            uploaded: 0,
            seeding_seconds: 0,
            download_rate,
            upload_rate: 0,
            peers,
            seeds: 0,
            pieces: 10,
            reachable: 10,
            scarce: false,
            tracker_error: None,
            proxy_problem: None,
        }
    }

    #[test]
    fn torrent_slot_tracker_yields_when_stalled_or_seeding_and_reclaims_on_recovery() {
        let mut tracker = TorrentSlotTracker::new(Duration::from_secs(20));
        let t0 = Instant::now();
        let zero_peers = sample_progress(TorrentPhase::Downloading, 0, 0);
        let slow = sample_progress(TorrentPhase::Downloading, 2, TORRENT_STALL_RATE_BPS - 1);
        let fast = sample_progress(TorrentPhase::Downloading, 2, TORRENT_STALL_RATE_BPS);
        let checking = sample_progress(TorrentPhase::Checking { progress: 0.5 }, 0, 0);
        let seeding = sample_progress(TorrentPhase::Seeding, 3, 0);

        // 刚开始 0 peers 不立即让槽；未满 20s 时继续等待
        assert_eq!(
            tracker.update(&zero_peers, true, t0),
            TorrentSlotAction::None
        );
        assert_eq!(
            tracker.update(&slow, true, t0 + Duration::from_secs(19)),
            TorrentSlotAction::None
        );
        // 校验本地文件期间重置停滞计时
        assert_eq!(
            tracker.update(&checking, true, t0 + Duration::from_secs(20)),
            TorrentSlotAction::None
        );
        assert_eq!(
            tracker.update(&zero_peers, true, t0 + Duration::from_secs(21)),
            TorrentSlotAction::None
        );
        // 连续停滞达到 20s 后自动让槽
        assert_eq!(
            tracker.update(&zero_peers, true, t0 + Duration::from_secs(41)),
            TorrentSlotAction::Yield
        );
        // 恢复有效下载速率连续 2 次 tick 后重新纳管槽位
        assert_eq!(
            tracker.update(&fast, false, t0 + Duration::from_secs(42)),
            TorrentSlotAction::None
        );
        assert_eq!(
            tracker.update(&fast, false, t0 + Duration::from_secs(43)),
            TorrentSlotAction::Reclaim
        );
        // 进入做种立即让槽
        assert_eq!(
            tracker.update(&seeding, true, t0 + Duration::from_secs(44)),
            TorrentSlotAction::Yield
        );
        assert_eq!(
            tracker.update(&seeding, false, t0 + Duration::from_secs(45)),
            TorrentSlotAction::None
        );
    }

    #[test]
    fn strip_ascii_suffix_handles_multibyte_utf8_without_panicking() {
        assert_eq!(strip_ascii_suffix_ignore_case("视频", ".mp4"), "视频");
        assert_eq!(
            strip_ascii_suffix_ignore_case("测试视频", ".mp4"),
            "测试视频"
        );
        assert_eq!(strip_ascii_suffix_ignore_case("视频.MP4", ".mp4"), "视频");
        assert_eq!(strip_ascii_suffix_ignore_case(".mp4", ".mp4"), "");
        assert_eq!(strip_ascii_suffix_ignore_case("a.MKV", ".mkv"), "a");
        assert_eq!(strip_ascii_suffix_ignore_case("笔记.文本", ".文本"), "笔记");
    }
}
