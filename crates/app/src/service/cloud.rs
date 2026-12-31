//! 通用云离线任务引擎（基于插件协议第 3 版 `provides.cloud`）：
//!
//! 任意实现了 `provides.cloud` 契约的已启用插件均可承接 `magnet:`、`ed2k://` 或 `.torrent` 的云端离线提交、
//! 进度轮询（`cloud.poll`）、文件清单列举（`cloud.files`）、直链获取与过期刷新（`cloud.link`）、
//! 宿主引擎高速多连接取回与统一摘要核验（`md5` / `sha1` / `sha256` / `gcid`）以及完成后临时副本清理（`cloud.cleanup`）。
//!
//! 历史内置 PikPak 迁出兼容策略：
//! - 已完成旧任务 100% 原样保留；
//! - 未完成旧任务（已提交轮询中、部分分片已取回本地）保留全部数据库进度与本地已下分片，绝不自动读取或移交旧
//!   `cloud_account` 凭据；未绑定云离线插件时给出清晰书面引导，用户安装并登录对应 `provides.cloud` 插件后即可无缝续传。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use hs_m3u8_core::{
    CancellationToken, FileOutputOptions, FileProgress, FileRequest, HttpErrorKind, Leftover,
    Proxy, Source, Url, WorkDirProblem,
};
use solen_plugin::{
    CloudChecksumAlgo, CloudOffloadRequest, CloudPollPhase, CloudScheme, Op, PluginError, Runner,
};

use super::{Event, Shared, Work, lock, throttled};
use crate::checksum::{self, ChecksumAlgorithm};
use crate::naming::{self, CloudPlace};
use crate::plugins::PluginAccountState;
use crate::store;
use crate::{CloudFile, CloudSpec, Error, Failure, FailureKind, Status, Task, TaskId, TaskSpec};

/// 云端仍在离线下载时的默认轮询间隔。
const POLL: Duration = Duration::from_secs(5);
/// 单文件直链被拒时最多重取直链的次数。
const RELINKS: u32 = 3;
/// 云端轮询期间允许连续暂时性错误（网络波动/限流/5xx）的累计容忍时长。
const POLL_TOLERANCE: Duration = Duration::from_secs(5 * 60);
/// 云离线 `.torrent` 种子文件允许的最大字节数（16 MiB，防 OOM）。
pub(super) const MAX_CLOUD_TORRENT_BYTES: u64 = 16 * 1024 * 1024;

/// 返回任务私有的云离线 `.torrent` 缓存文件路径（`<data_dir>/tmp/cloud-torrents/task-<id>.torrent`）。
pub(super) fn cloud_torrent_cache_path(data_dir: &Path, id: TaskId) -> PathBuf {
    data_dir
        .join("tmp")
        .join("cloud-torrents")
        .join(format!("task-{}.torrent", id.0))
}

/// 当前已安装且声明 `provides.cloud` 的插件概览，供上层选择云离线通道。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudPluginOption {
    pub plugin_id: String,
    pub name: String,
    pub schemes: Vec<CloudScheme>,
    pub requires_account: bool,
    pub account_id: Option<String>,
    /// 该插件此刻是否已就绪（无需账号，或已有有效已登录账号）。
    pub ready: bool,
}

/// 运行中的云离线任务的进度。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudProgress {
    /// 云端仍在离线下载：阶段与百分比（0 到 100）
    Remote { phase: CloudPhase, percent: u8 },
    /// 云端离线已完成，正在列举文件列表
    Listing,
    /// 正在取回第 `index` 个文件（从 0 起），共 `count` 个；`done` 为之前文件已完成字节数，`total` 为全部未跳过文件总字节数，
    /// `received` 为本次运行从网络读到的累计字节数
    Fetching {
        index: usize,
        count: usize,
        done: u64,
        total: u64,
        received: u64,
        file: Box<FileProgress>,
    },
    /// 第 `index` 个文件（保存位置 `output`）在云端已删除或移入回收站，跳过它
    Skipped { index: usize, output: PathBuf },
    /// 正在核验第 `index` 个文件的摘要，已读 `checked` 字节
    Verifying {
        index: usize,
        count: usize,
        done: u64,
        total: u64,
        checked: u64,
    },
}

/// 云端离线下载尚未完成时的阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudPhase {
    Queued,
    Running,
    Paused,
}

/// 准备就绪的云离线任务句柄。
pub(super) struct CloudRun {
    pub cancel: CancellationToken,
    pub speed_limit: tokio::sync::watch::Sender<Option<std::num::NonZeroU64>>,
    pub work: Work<(Outcome, Vec<Leftover>)>,
}

/// 云离线任务停止的结果。
pub(super) enum Outcome {
    /// 全部文件取回并核验通过：总字节数
    Finished(u64),
    /// 云端离线完成并列完文件后，本地取回阶段因下载并发名额已满转入排队
    Queued,
    Paused,
    Failed(Failure),
}

impl Shared {
    /// 列出所有已启用且声明了 `provides.cloud` 的插件及其当前账号就绪状态。
    pub(super) fn cloud_plugins(&self) -> Vec<CloudPluginOption> {
        let runners = self.plugins.active_runners();
        if runners.is_empty() {
            return Vec::new();
        }
        let mut store = lock(&self.store);
        let Ok(tx) = store.transaction() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (plugin_id, runner) in runners {
            let manifest = &runner.plugin().manifest;
            let Some(cloud_spec) = manifest.provides.as_ref().and_then(|p| p.cloud.as_ref()) else {
                continue;
            };
            let accounts = store::plugin_accounts(&tx, &plugin_id).unwrap_or_default();
            let active_account = accounts
                .iter()
                .find(|a| a.is_default && a.state == PluginAccountState::Active)
                .or_else(|| {
                    accounts
                        .iter()
                        .find(|a| a.state == PluginAccountState::Active)
                })
                .map(|a| a.account_id.clone());
            let ready = !cloud_spec.accounts || active_account.is_some();
            out.push(CloudPluginOption {
                plugin_id,
                name: manifest.name.clone(),
                schemes: cloud_spec.schemes.clone(),
                requires_account: cloud_spec.accounts,
                account_id: active_account,
                ready,
            });
        }
        out
    }

    /// 查找指定 `plugin_id`（或兼容缺省）且支持 `scheme` 的就绪 `provides.cloud` 插件与生效账号。
    pub(super) fn resolve_ready_cloud_plugin_in(
        &self,
        tx: &rusqlite::Transaction<'_>,
        preferred_plugin: Option<&str>,
        preferred_account: Option<&str>,
        scheme: CloudScheme,
    ) -> Result<(String, Option<String>), Error> {
        let runners = self.plugins.active_runners();
        let mut matched_without_login = false;
        for (plugin_id, runner) in runners {
            if let Some(target) = preferred_plugin
                && plugin_id != target
            {
                continue;
            }
            let manifest = &runner.plugin().manifest;
            let Some(cloud_spec) = manifest.provides.as_ref().and_then(|p| p.cloud.as_ref()) else {
                continue;
            };
            if !cloud_spec.supports_scheme(scheme) {
                if preferred_plugin.is_some() {
                    return Err(Error::InvalidInput(format!(
                        "插件 {plugin_id} 不支持 {} 协议的云离线",
                        scheme.as_str()
                    )));
                }
                continue;
            }
            if !cloud_spec.accounts {
                return Ok((plugin_id, preferred_account.map(str::to_owned)));
            }
            let accounts = store::plugin_accounts(tx, &plugin_id)?;
            let selected = if let Some(acc) = preferred_account {
                accounts
                    .iter()
                    .find(|a| a.account_id == acc && a.state == PluginAccountState::Active)
                    .map(|a| a.account_id.clone())
            } else {
                accounts
                    .iter()
                    .find(|a| a.is_default && a.state == PluginAccountState::Active)
                    .or_else(|| {
                        accounts
                            .iter()
                            .find(|a| a.state == PluginAccountState::Active)
                    })
                    .map(|a| a.account_id.clone())
            };
            if let Some(acc) = selected {
                return Ok((plugin_id, Some(acc)));
            }
            matched_without_login = true;
        }
        if matched_without_login {
            return Err(Error::NotLoggedIn);
        }
        Err(Error::InvalidInput(match preferred_plugin {
            Some(id) => format!("未安装或未启用支持云离线（provides.cloud）的插件 {id}"),
            None => format!(
                "未安装支持 {} 的云离线插件：请先在插件市场安装并登录云离线插件",
                scheme.as_str()
            ),
        }))
    }

    /// 备好云离线任务 `task`（经代理 `proxy`）；绝不读取或移交历史 `cloud_account` 凭据。
    pub(super) fn launch_cloud(
        self: &Arc<Self>,
        tx: &rusqlite::Transaction<'_>,
        task: &Task,
        proxy: Proxy,
    ) -> Result<CloudRun, Error> {
        struct CloudBinding {
            runner: Arc<Runner>,
            account_id: Option<String>,
            configured_hosts: std::collections::BTreeSet<String>,
        }
        let spec = task.spec.cloud().expect("只为云离线任务开始").clone();
        let plugin_binding: Result<CloudBinding, Failure> = match spec.plugin.as_deref() {
            None => {
                // 历史内置 PikPak 迁出旧任务：保留全部本地分片与数据库进度，给出清晰书面引导，绝不自动移交旧凭据
                Err(Failure {
                    kind: FailureKind::CloudLogin,
                    message: legacy_pikpak_migration_guidance(spec.root.is_some()),
                    detail: None,
                })
            }
            Some(plugin_id) => match self.plugins.runner(plugin_id) {
                None => Err(Failure {
                    kind: FailureKind::Plugin,
                    message: format!(
                        "未找到云离线插件 {plugin_id}：已保留全部已下载分片与进度，请安装并启用该插件后继续"
                    ),
                    detail: None,
                }),
                Some(runner) => {
                    let manifest = &runner.plugin().manifest;
                    let Some(cloud_spec) =
                        manifest.provides.as_ref().and_then(|p| p.cloud.as_ref())
                    else {
                        return Err(Error::InvalidInput(format!(
                            "插件 {plugin_id} 未声明 provides.cloud 契约"
                        )));
                    };
                    let account = if cloud_spec.accounts {
                        let accounts = store::plugin_accounts(tx, plugin_id)?;
                        let target_acc = task.plugin_account.as_deref();
                        let found = if let Some(acc) = target_acc {
                            accounts
                                .iter()
                                .find(|a| {
                                    a.account_id == acc && a.state == PluginAccountState::Active
                                })
                                .map(|a| a.account_id.clone())
                        } else {
                            accounts
                                .iter()
                                .find(|a| a.is_default && a.state == PluginAccountState::Active)
                                .or_else(|| {
                                    accounts
                                        .iter()
                                        .find(|a| a.state == PluginAccountState::Active)
                                })
                                .map(|a| a.account_id.clone())
                        };
                        match found {
                            Some(acc) => Some(acc),
                            None => {
                                return Ok(immediate_cloud_failure(Failure {
                                    kind: FailureKind::CloudLogin,
                                    message: format!(
                                        "云离线插件「{}」尚未登录有效账号，请登录后继续（已保留全部已下载分片与进度）",
                                        manifest.name
                                    ),
                                    detail: None,
                                }));
                            }
                        }
                    } else {
                        task.plugin_account.clone()
                    };
                    let mut configured_hosts = std::collections::BTreeSet::new();
                    for val in runner.user_settings().values() {
                        collect_hosts_from_value(val, &mut configured_hosts);
                    }
                    Ok(CloudBinding {
                        runner,
                        account_id: account,
                        configured_hosts,
                    })
                }
            },
        };

        let cancel = CancellationToken::new();
        let (speed_tx, speed_rx) = tokio::sync::watch::channel(task.speed_limit);
        let shared = self.clone();
        let (task, token) = (task.clone(), cancel.clone());
        let work = Box::pin(async move {
            let CloudBinding {
                runner,
                account_id,
                configured_hosts,
            } = match plugin_binding {
                Ok(binding) => binding,
                Err(failure) => return (Outcome::Failed(failure), Vec::new()),
            };
            let leftovers = Mutex::new(Vec::new());
            let plugin_proxy = resolve_plugin_proxy(&proxy);
            let ctx = Ctx {
                runner: &runner,
                account_id: account_id.as_deref(),
                proxy: &proxy,
                plugin_proxy: plugin_proxy.as_ref(),
                configured_hosts: &configured_hosts,
                cancel: &token,
                speed_limit: &speed_rx,
                leftovers: &leftovers,
            };
            let outcome = match shared.run_cloud(&task, ctx).await {
                Ok(bytes) => Outcome::Finished(bytes),
                Err(Stop::Queued) => Outcome::Queued,
                Err(Stop::Paused) => Outcome::Paused,
                Err(Stop::Failed(failure)) => Outcome::Failed(failure),
            };
            (outcome, lock(&leftovers).split_off(0))
        });
        Ok(CloudRun {
            cancel,
            speed_limit: speed_tx,
            work,
        })
    }

    async fn run_cloud(self: &Arc<Self>, task: &Task, ctx: Ctx<'_>) -> Result<u64, Stop> {
        let id = task.id;
        let mut spec = task.spec.cloud().expect("只为云离线任务开始").clone();
        if spec.job.is_none() {
            let job_id = self.submit_cloud(id, task, ctx).await?;
            spec.job = Some(job_id);
        }
        let (root, work_dir, files) = match (&spec.root, &task.work_dir) {
            (Some(root), Some(work_dir)) => {
                let files = self
                    .write(|tx| store::cloud_files(tx, id))
                    .map_err(Stop::store)?;
                (root.clone(), work_dir.clone(), files)
            }
            (None, None) => {
                let listed = self.list_cloud(id, &spec, ctx).await?;
                if ctx.cancel.is_cancelled() {
                    return Err(Stop::Paused);
                }
                match self.acquire_cloud_fetch_slot(id) {
                    Ok(true) => listed,
                    Ok(false) => return Err(Stop::Queued),
                    Err(Error::Closed) => return Err(Stop::Paused),
                    Err(error) => return Err(Stop::store(error)),
                }
            }
            _ => unreachable!("存储约束保证云离线根路径与任务目录成对存在"),
        };

        let count = files.len();
        let mut total: u64 = files
            .iter()
            .filter(|file| !file.skipped)
            .map(|file| file.size)
            .sum();
        let mut done: u64 = files
            .iter()
            .filter(|file| file.done)
            .map(|file| file.size)
            .sum();
        let mut received = 0u64;
        let job_id = spec.job.as_deref().expect("列文件之前已提交");
        let mut kept = files.iter().filter(|file| !file.skipped).count();

        for (index, file) in files.iter().enumerate() {
            if file.done || file.skipped {
                continue;
            }
            let file_dir = work_dir.join(index.to_string());
            let output = output_of(&root, &file.path);
            let at = Position {
                id,
                index,
                count,
                done,
                total,
                received,
            };
            match (exists(&output).await.map_err(Stop::Failed)?, file.fetched) {
                (true, true) => {}
                (true, false) => {
                    self.verify_cloud_file(at, file, &output, &file_dir, ctx.cancel, false)
                        .await?;
                    self.write(|tx| {
                        store::set_cloud_file_fetched(tx, id, index, true)?;
                        store::set_cloud_file_done(tx, id, index, true)
                    })
                    .map_err(Stop::store)?;
                    done += file.size;
                    continue;
                }
                (false, _) => match self
                    .fetch_cloud_file(at, file, &output, &file_dir, job_id, ctx)
                    .await?
                {
                    Some(read) => {
                        received += read;
                        self.write(|tx| store::set_cloud_file_fetched(tx, id, index, true))
                            .map_err(Stop::store)?;
                    }
                    None => {
                        // 若该文件目录已存在本地已下载分片（如历史 PikPak 旧任务或部分取回任务误绑到不同账号/插件），
                        // 严禁清空本地分片目录，立即按账号或插件不匹配硬失败并完整保留本地分片！
                        if exists(&file_dir).await.unwrap_or(false) {
                            return Err(Stop::failed(
                                FailureKind::CloudLogin,
                                "云端未找到原离线文件，可能绑定的云离线插件或账号与原任务不一致；已完整保留本地已下载分片，请核对绑定的插件与账号后重试"
                                    .to_owned(),
                            ));
                        }
                        self.reset_file_dir(&file_dir, &output, ctx.cancel).await?;
                        self.write(|tx| store::set_cloud_file_skipped(tx, id, index))
                            .map_err(Stop::store)?;
                        self.cloud_progress(
                            id,
                            CloudProgress::Skipped {
                                index,
                                output: output.clone(),
                            },
                        );
                        total = total.saturating_sub(file.size);
                        kept = kept.saturating_sub(1);
                        continue;
                    }
                },
            }
            self.verify_cloud_file(at, file, &output, &file_dir, ctx.cancel, true)
                .await?;
            self.write(|tx| store::set_cloud_file_done(tx, id, index, true))
                .map_err(Stop::store)?;
            done += file.size;
        }
        if kept == 0 {
            return Err(Stop::failed(
                FailureKind::CloudLogin,
                "云端未找到原离线文件（可能已被删除，或当前绑定的云离线插件与账号非原任务所属账号）".to_owned(),
            ));
        }

        // 全部文件校验通过后，尽最大努力清理插件自建的云端临时副本（失败不影响已完成结果）
        if ctx.runner.plugin().manifest.ops.contains(&Op::CloudCleanup) {
            let file_ids: Vec<String> = files.iter().map(|f| f.id.clone()).collect();
            let cleanup_cancel = CancellationToken::new();
            let _ = ctx
                .runner
                .cloud_cleanup(
                    ctx.account_id,
                    job_id,
                    &file_ids,
                    ctx.plugin_proxy,
                    &cleanup_cancel,
                )
                .await;
        }

        let removed = tokio::fs::remove_dir(&work_dir).await;
        if let Err(error) = removed
            && error.kind() != std::io::ErrorKind::NotFound
        {
            self.events.send(Event::Orphaned {
                paths: vec![work_dir],
                reason: format!("删不掉：{error}"),
            });
        }
        Ok(total)
    }

    /// 向 `provides.cloud` 插件提交 `cloud.offload` 并落库 `job_id`。
    async fn submit_cloud(
        self: &Arc<Self>,
        id: TaskId,
        task: &Task,
        ctx: Ctx<'_>,
    ) -> Result<String, Stop> {
        let torrent_cache = cloud_torrent_cache_path(&self.data_dir, id);
        let torrent_bytes = if task.spec.url.scheme() == "file" {
            let source_path = if tokio::fs::try_exists(&torrent_cache).await.unwrap_or(false) {
                torrent_cache.clone()
            } else {
                task.spec.url.to_file_path().map_err(|()| {
                    Stop::failed(
                        FailureKind::Unsupported,
                        "云离线种子文件路径无效".to_owned(),
                    )
                })?
            };
            let meta = tokio::fs::metadata(&source_path).await.map_err(|err| {
                Stop::failed(
                    FailureKind::Disk,
                    format!("无法读取云离线种子文件 {}：{err}", source_path.display()),
                )
            })?;
            if meta.len() > MAX_CLOUD_TORRENT_BYTES {
                return Err(Stop::failed(
                    FailureKind::Unsupported,
                    format!(
                        "种子文件超过 {} MiB 上限",
                        MAX_CLOUD_TORRENT_BYTES / (1024 * 1024)
                    ),
                ));
            }
            let raw = tokio::fs::read(&source_path).await.map_err(|err| {
                Stop::failed(FailureKind::Disk, format!("读取云离线种子文件失败：{err}"))
            })?;
            Some(raw)
        } else {
            None
        };
        let restored_ed2k = if task.spec.url.scheme() == "ed2k" {
            task.spec
                .url
                .as_str()
                .strip_prefix("ed2k:|")
                .map(|rest| format!("ed2k://|{rest}"))
        } else {
            None
        };
        let (scheme, uri, torrent_b64) = match task.spec.url.scheme() {
            "magnet" => (CloudScheme::Magnet, Some(task.spec.url.as_str()), None),
            "ed2k" => (
                CloudScheme::Ed2k,
                Some(restored_ed2k.as_deref().unwrap_or(task.spec.url.as_str())),
                None,
            ),
            "file" if torrent_bytes.is_some() => (
                CloudScheme::Torrent,
                None,
                torrent_bytes
                    .as_deref()
                    .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes)),
            ),
            other => {
                return Err(Stop::failed(
                    FailureKind::Unsupported,
                    format!("云离线不支持 {other} 协议"),
                ));
            }
        };
        let out = ctx
            .runner
            .cloud_offload(
                CloudOffloadRequest {
                    account_id: ctx.account_id,
                    scheme,
                    uri,
                    torrent_base64: torrent_b64.as_deref(),
                    name: (!task.spec.title.is_empty()).then_some(task.spec.title.as_str()),
                    proxy: ctx.plugin_proxy,
                },
                ctx.cancel,
            )
            .await
            .map_err(Stop::plugin)?;
        self.write(|tx| store::set_cloud_job(tx, id, &out.job_id))
            .map_err(Stop::store)?;
        let _ = tokio::fs::remove_file(&torrent_cache).await;
        Ok(out.job_id)
    }

    /// 轮询 `cloud.poll` 直到完成，再经 `cloud.files` 列举文件并定下本地根目录与任务目录。
    async fn list_cloud(
        self: &Arc<Self>,
        id: TaskId,
        spec: &CloudSpec,
        ctx: Ctx<'_>,
    ) -> Result<(PathBuf, PathBuf, Vec<CloudFile>), Stop> {
        let job_id = spec.job.as_deref().expect("列文件之前已提交");
        let mut failing: Option<tokio::time::Instant> = None;
        let file_ref = loop {
            let poll = match ctx
                .runner
                .cloud_poll(ctx.account_id, job_id, ctx.plugin_proxy, ctx.cancel)
                .await
            {
                Ok(out) => {
                    failing = None;
                    out
                }
                Err(PluginError::Cancelled) => return Err(Stop::Paused),
                Err(err) if plugin_error_transient(&err) => {
                    let since = *failing.get_or_insert_with(tokio::time::Instant::now);
                    if since.elapsed() >= POLL_TOLERANCE {
                        return Err(Stop::plugin(err));
                    }
                    until(ctx.cancel, tokio::time::sleep(POLL)).await?;
                    continue;
                }
                Err(err) => return Err(Stop::plugin(err)),
            };
            let phase = match poll.phase {
                CloudPollPhase::Queued => Some(CloudPhase::Queued),
                CloudPollPhase::Running => Some(CloudPhase::Running),
                CloudPollPhase::Paused => Some(CloudPhase::Paused),
                CloudPollPhase::Complete | CloudPollPhase::Failed | CloudPollPhase::Missing => None,
            };
            if let Some(phase) = phase {
                self.cloud_progress(
                    id,
                    CloudProgress::Remote {
                        phase,
                        percent: poll.progress,
                    },
                );
            }
            match poll.phase {
                CloudPollPhase::Complete => break poll.file_ref,
                CloudPollPhase::Missing => {
                    self.write(|tx| store::clear_cloud_job(tx, id))
                        .map_err(Stop::store)?;
                    return Err(Stop::failed(
                        FailureKind::CloudFailed,
                        "云端离线任务已不存在：继续将重新提交离线任务".to_owned(),
                    ));
                }
                CloudPollPhase::Failed => {
                    let reason = poll
                        .message
                        .unwrap_or_else(|| "云端未返回具体原因".to_owned());
                    self.write(|tx| store::clear_cloud_job(tx, id))
                        .map_err(Stop::store)?;
                    return Err(Stop::failed(
                        FailureKind::CloudFailed,
                        format!("云端离线下载失败：{reason}；继续将重新提交离线任务"),
                    ));
                }
                CloudPollPhase::Queued | CloudPollPhase::Running | CloudPollPhase::Paused => {
                    until(ctx.cancel, tokio::time::sleep(POLL)).await?;
                }
            }
        };

        self.cloud_progress(id, CloudProgress::Listing);
        let listed = ctx
            .runner
            .cloud_files(
                ctx.account_id,
                job_id,
                file_ref.as_deref(),
                ctx.plugin_proxy,
                ctx.cancel,
            )
            .await
            .map_err(Stop::plugin)?;

        let mut active_items: Vec<_> = listed.files.into_iter().filter(|f| !f.trashed).collect();
        if active_items.is_empty() {
            return Err(Stop::failed(
                FailureKind::CloudFailed,
                "云端离线结果为空或文件已全部移入回收站".to_owned(),
            ));
        }
        let incomplete: Vec<&str> = active_items
            .iter()
            .filter(|f| !f.complete)
            .map(|f| {
                if f.path.is_empty() {
                    f.id.as_str()
                } else {
                    f.path.as_str()
                }
            })
            .collect();
        if !incomplete.is_empty() {
            return Err(Stop::failed(
                FailureKind::CloudFailed,
                format!(
                    "云端有 {} 个文件尚未下载完整：{}",
                    incomplete.len(),
                    incomplete.join("、")
                ),
            ));
        }

        let is_folder = listed.is_folder || active_items.len() > 1;
        let paths = if is_folder {
            let places: Vec<CloudPlace> = active_items
                .iter()
                .map(|item| {
                    let parts: Vec<&str> = item
                        .path
                        .split('/')
                        .filter(|s| !s.is_empty() && !matches!(*s, "." | ".."))
                        .collect();
                    let (folders, file_name) = match parts.split_last() {
                        Some((last, parents)) => (
                            parents
                                .iter()
                                .enumerate()
                                .map(|(i, p)| ((*p).to_owned(), format!("d{i}:{p}")))
                                .collect(),
                            (*last).to_owned(),
                        ),
                        None => (Vec::new(), item.id.clone()),
                    };
                    CloudPlace {
                        folders,
                        file: (file_name, item.id.clone()),
                    }
                })
                .collect();
            naming::cloud_paths(&places)
        } else {
            vec![String::new()]
        };

        let root_title = listed
            .root_name
            .filter(|n| !n.trim().is_empty())
            .or_else(|| {
                active_items
                    .first()
                    .and_then(|f| f.path.rsplit('/').next())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| job_id.to_owned());

        let files: Vec<CloudFile> = active_items
            .drain(..)
            .zip(paths)
            .map(|(item, path)| {
                let (checksum_algo, digest) = match item.checksum {
                    Some(cs) => {
                        let algo = match cs.algorithm {
                            CloudChecksumAlgo::Md5 => ChecksumAlgorithm::Md5,
                            CloudChecksumAlgo::Sha1 => ChecksumAlgorithm::Sha1,
                            CloudChecksumAlgo::Sha256 => ChecksumAlgorithm::Sha256,
                            CloudChecksumAlgo::Gcid => ChecksumAlgorithm::Gcid,
                        };
                        (Some(algo), cs.value)
                    }
                    None => (None, String::new()),
                };
                CloudFile {
                    id: item.id,
                    path,
                    size: item.size,
                    checksum_algo,
                    gcid: digest,
                    fetched: false,
                    done: false,
                    skipped: false,
                }
            })
            .collect();

        loop {
            let taken = self.write(store::taken_paths).map_err(Stop::store)?;
            let seen = taken.clone();
            let (folder, name, single, fallback) = (
                spec.folder.clone(),
                root_title.clone(),
                !is_folder,
                job_id.to_owned(),
            );
            let (_, root) = super::named(&spec.folder, move || {
                naming::cloud_root_for(&folder, &name, single, &fallback, &taken)
            })
            .await
            .map_err(Stop::store)?;
            let work_dir = naming::file_work_dir(&root);
            let rooted = self.change(|tx| {
                store::set_cloud_root(tx, id, &root, &work_dir, &files)?;
                store::get(tx, id)?.ok_or(Error::NotFound(id))
            });
            match rooted {
                Ok(_) => return Ok((root, work_dir, files)),
                Err(Error::PathTaken(path))
                    if !seen.contains(&naming::path_key(&path.to_string_lossy())) => {}
                Err(error) => return Err(Stop::store(error)),
            }
        }
    }

    /// 经插件 `cloud.link` 获取或刷新直链，交给宿主引擎多连接断点续传取回第 `at.index` 个文件。
    async fn fetch_cloud_file(
        self: &Arc<Self>,
        at: Position,
        file: &CloudFile,
        output: &Path,
        file_dir: &Path,
        job_id: &str,
        ctx: Ctx<'_>,
    ) -> Result<Option<u64>, Stop> {
        let mut relinked = 0u32;
        let mut reset = false;
        let mut received = 0u64;
        loop {
            let link_out = ctx
                .runner
                .cloud_link(
                    ctx.account_id,
                    job_id,
                    &file.id,
                    ctx.plugin_proxy,
                    ctx.cancel,
                )
                .await
                .map_err(Stop::plugin)?;
            if link_out.trashed || link_out.gone {
                return Ok(None);
            }
            let raw_url = link_out.url.ok_or_else(|| {
                Stop::failed(
                    FailureKind::CloudApi,
                    format!("云离线插件未返回 {} 的下载地址", file.path),
                )
            })?;
            let link = Url::parse(&raw_url).map_err(|err| {
                Stop::failed(
                    FailureKind::CloudApi,
                    format!("云离线插件返回的直链不合法：{err}"),
                )
            })?;
            // 强制对 cloud.link 返回的直链及重定向链逐跳执行 SSRF 校验，防止恶意插件借宿主下载引擎触达云元数据、本机或未授权内网
            let (verified_link, verified_headers) = resolve_and_verify_cloud_link(
                &link,
                &link_out.headers,
                ctx.proxy,
                ctx.configured_hosts,
                ctx.cancel,
            )
            .await?;
            let mut source = Source::new(verified_link);
            source.http.proxy = ctx.proxy.clone();
            source.http.headers = verified_headers;
            let mut options = FileOutputOptions::new(output.to_path_buf());
            options.work_dir = Some(file_dir.to_path_buf());
            let mut request = FileRequest::new(source, options);
            // 保留对历史已下 PikPak 分片目录 `pikpak:<id>:<gcid>` 的无缝续传兼容（零重复下载）
            request.identity = Some(cloud_file_identity(file, file_dir));
            request.speed_limit = *ctx.speed_limit.borrow();
            request.expected = Some(hs_m3u8_core::Expected {
                length: Some(file.size),
                ..hs_m3u8_core::Expected::default()
            });
            let job = self.engine.start_file(request).map_err(Stop::core)?;
            let control = job.control();
            let finished = CancellationToken::new();
            let events = self.events.clone();
            let speed = self.speed.clone();
            let before = at.received + received;
            let mut last_received = 0u64;
            let forwarding = tokio::spawn(throttled(
                control.progress(),
                finished.clone(),
                move |progress: FileProgress| {
                    let delta = progress.received.saturating_sub(last_received);
                    last_received = progress.received;
                    speed.record_core_bytes(delta);
                    events.send(Event::CloudProgress {
                        id: at.id,
                        progress: Box::new(CloudProgress::Fetching {
                            index: at.index,
                            count: at.count,
                            done: at.done,
                            total: at.total,
                            received: before + progress.received,
                            file: Box::new(progress),
                        }),
                    });
                },
            ));
            let mut speed_rx = ctx.speed_limit.clone();
            let waiting = job.wait();
            tokio::pin!(waiting);
            let result = loop {
                tokio::select! {
                    result = &mut waiting => break result,
                    Ok(()) = speed_rx.changed() => {
                        control.set_speed_limit(*speed_rx.borrow_and_update());
                    }
                    () = ctx.cancel.cancelled() => {
                        control.cancel();
                        break waiting.await;
                    }
                }
            };
            finished.cancel();
            forwarding
                .await
                .expect("转发进度的任务不会 panic，运行时关闭时本任务也一起丢弃");
            let read = control.progress().borrow().received;
            received += read;
            let error = match result {
                Ok(fetched) => {
                    lock(ctx.leftovers).extend(fetched.leftovers);
                    return Ok(Some(received));
                }
                Err(hs_m3u8_core::Error::Cancelled) => return Err(Stop::Paused),
                Err(error) => error,
            };
            if unresumable(&error) {
                if reset {
                    return Err(Stop::failed(
                        FailureKind::CloudFailed,
                        format!("{} 的直链重下后仍核对不上：{error}", output.display()),
                    ));
                }
                reset = true;
                self.reset_file_dir(file_dir, output, ctx.cancel).await?;
                continue;
            }
            if !link_rejected(&error) {
                return Err(Stop::core(error));
            }
            if read > 0 {
                relinked = 0;
            }
            if relinked == RELINKS {
                return Err(Stop::failed(
                    FailureKind::CloudFailed,
                    format!(
                        "{} 的直链接连重取了 {RELINKS} 次仍无法下载：{error}",
                        output.display()
                    ),
                ));
            }
            relinked += 1;
        }
    }

    /// 使用宿主统一校验层（`md5` / `sha1` / `sha256` / `gcid`）核验已取回文件。
    async fn verify_cloud_file(
        self: &Arc<Self>,
        at: Position,
        file: &CloudFile,
        output: &Path,
        file_dir: &Path,
        cancel: &CancellationToken,
        owned: bool,
    ) -> Result<(), Stop> {
        let Some(algo) = file.checksum_algo else {
            // 插件未提供摘要时核对精确文件长度
            let meta = tokio::fs::metadata(output).await.map_err(|err| {
                Stop::failed(
                    FailureKind::Disk,
                    format!("读不了 {}：{err}", output.display()),
                )
            })?;
            if meta.len() == file.size {
                return Ok(());
            }
            let what = format!("有 {} 字节，云端记录为 {} 字节", meta.len(), file.size);
            return self
                .handle_verify_mismatch(at, output, file_dir, cancel, owned, &what)
                .await;
        };

        let (path, size, cancelled) = (output.to_path_buf(), file.size, cancel.clone());
        let events = self.events.clone();
        let checked = tokio::task::spawn_blocking(move || {
            checksum::compute_algorithm(&path, algo, Some(size), &cancelled, |checked| {
                events.send(Event::CloudProgress {
                    id: at.id,
                    progress: Box::new(CloudProgress::Verifying {
                        index: at.index,
                        count: at.count,
                        done: at.done,
                        total: at.total,
                        checked,
                    }),
                });
            })
        })
        .await
        .expect("校验不会 panic，运行时关闭时本任务也一起丢弃");

        let outcome = match checked {
            Ok(res) => res,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => return Err(Stop::Paused),
            Err(err) => {
                return Err(Stop::failed(
                    FailureKind::Disk,
                    format!("读不了 {}：{err}", output.display()),
                ));
            }
        };

        let what = match outcome {
            Ok(actual) if actual.eq_ignore_ascii_case(&file.gcid) => return Ok(()),
            Ok(actual) => format!(
                "与云端 {} 摘要不符（期望 {}，实际 {actual}）",
                algo.code().to_ascii_uppercase(),
                file.gcid
            ),
            Err(read) => format!("有 {read} 字节，云端记录为 {} 字节", file.size),
        };
        self.handle_verify_mismatch(at, output, file_dir, cancel, owned, &what)
            .await
    }

    async fn handle_verify_mismatch(
        self: &Arc<Self>,
        at: Position,
        output: &Path,
        file_dir: &Path,
        cancel: &CancellationToken,
        owned: bool,
        what: &str,
    ) -> Result<(), Stop> {
        if !owned {
            return Err(Stop::failed(
                FailureKind::OutputTaken,
                format!(
                    "保存位置上已有 {}，{what}，不是这个任务取回的：挪走后再继续",
                    output.display()
                ),
            ));
        }
        if let Err(error) = tokio::fs::remove_file(output).await {
            return Err(Stop::failed(
                FailureKind::Disk,
                format!(
                    "{} {what}，删不掉（{error}）：先手动删掉它再继续",
                    output.display()
                ),
            ));
        }
        self.reset_file_dir(file_dir, output, cancel).await?;
        self.write(|tx| store::set_cloud_file_fetched(tx, at.id, at.index, false))
            .map_err(Stop::store)?;
        Err(Stop::failed(
            FailureKind::Integrity,
            format!("{} {what}，已删掉，继续时重下这个文件", output.display()),
        ))
    }

    async fn reset_file_dir(
        &self,
        file_dir: &Path,
        output: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), Stop> {
        let leftovers = self
            .engine
            .discard(file_dir, hs_m3u8_core::Unsettled::Fail, cancel)
            .await
            .map_err(Stop::core)?;
        match leftovers.first() {
            None => Ok(()),
            Some(leftover) => Err(Stop::failed(
                FailureKind::Disk,
                format!("{} 的任务目录删不掉：{leftover}", output.display()),
            )),
        }
    }

    fn cloud_progress(&self, id: TaskId, progress: CloudProgress) {
        self.events.send(Event::CloudProgress {
            id,
            progress: Box::new(progress),
        });
    }

    /// 放弃云离线任务的文件：各文件的核心任务目录、已装上的输出，再删空了的目录。
    pub(super) async fn discard_cloud(
        self: &Arc<Self>,
        id: TaskId,
        spec: &CloudSpec,
        work_dir: Option<&Path>,
    ) -> Result<(), Error> {
        let _ = tokio::fs::remove_file(cloud_torrent_cache_path(&self.data_dir, id)).await;
        let (Some(root), Some(work_dir)) = (&spec.root, work_dir) else {
            return Ok(());
        };
        let files = self.write(|tx| store::cloud_files(tx, id))?;
        let left = |reason: String| Error::ContentLeft {
            id,
            cause: Box::new(Error::InvalidInput(reason)),
        };
        for index in 0..files.len() {
            let dir = work_dir.join(index.to_string());
            let leftovers = self
                .engine
                .discard(
                    &dir,
                    hs_m3u8_core::Unsettled::Fail,
                    &CancellationToken::new(),
                )
                .await?;
            if let Some(leftover) = leftovers.first() {
                return Err(left(leftover.to_string()));
            }
        }
        for file in files.iter().filter(|file| file.fetched) {
            let output = output_of(root, &file.path);
            match tokio::fs::remove_file(&output).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(left(format!("删不掉 {}：{error}", output.display()))),
            }
        }
        let mut dirs: Vec<PathBuf> = files
            .iter()
            .filter(|file| !file.path.is_empty())
            .flat_map(|file| {
                let output = output_of(root, &file.path);
                output
                    .ancestors()
                    .skip(1)
                    .take_while(|dir| dir.starts_with(root))
                    .map(Path::to_path_buf)
                    .collect::<Vec<_>>()
            })
            .collect();
        dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
        dirs.dedup();
        dirs.push(work_dir.to_path_buf());
        for dir in dirs {
            match tokio::fs::remove_dir(&dir).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(left(format!(
                        "删不掉 {}（里面可能有不是这个任务的文件）：{error}",
                        dir.display()
                    )));
                }
            }
        }
        Ok(())
    }
}

/// 生成历史内置 PikPak 迁出后的书面迁移引导说明（绝不自动移交旧凭据）。
pub(crate) fn legacy_pikpak_migration_guidance(has_local_files: bool) -> String {
    if has_local_files {
        "内置 PikPak 已迁出为独立云离线插件，所有已下载分片与进度均已完整保留（旧账号凭据不会自动移交）。请在下方选择已登录的云离线插件绑定并继续下载，或前往插件页安装云离线插件。"
            .to_owned()
    } else {
        "内置 PikPak 已迁出为独立云离线插件，原云端任务记录已完整保留（旧账号凭据不会自动移交）。请在下方选择已登录的云离线插件绑定并继续取回，或前往插件页安装云离线插件。"
            .to_owned()
    }
}

fn immediate_cloud_failure(failure: Failure) -> CloudRun {
    let cancel = CancellationToken::new();
    let (speed_tx, _) = tokio::sync::watch::channel(None);
    CloudRun {
        cancel,
        speed_limit: speed_tx,
        work: Box::pin(async move { (Outcome::Failed(failure), Vec::new()) }),
    }
}

/// 恒定生成云离线文件身份：
/// 仅当 `file_dir` 中已存在历史旧内置 PikPak 写入的 `"pikpak:"` 状态标记时沿用 `pikpak:<id>:<gcid>` 实现零重下续传；
/// 所有新任务自首次创建起恒定使用 `cloud:<id>:<gcid>`，避免暂停续传或直链刷新后 identity 漂移清空分片。
fn cloud_file_identity(file: &CloudFile, file_dir: &Path) -> String {
    if file.checksum_algo == Some(ChecksumAlgorithm::Gcid)
        && !file.gcid.is_empty()
        && work_dir_has_legacy_pikpak_identity(file_dir, &file.id, &file.gcid)
    {
        format!("pikpak:{}:{}", file.id, file.gcid)
    } else if !file.gcid.is_empty() {
        format!("cloud:{}:{}", file.id, file.gcid)
    } else {
        format!("cloud:{}:{}", file.id, file.size)
    }
}

fn work_dir_has_legacy_pikpak_identity(file_dir: &Path, file_id: &str, gcid: &str) -> bool {
    let job_path = file_dir.join("job.json");
    let Ok(meta) = std::fs::metadata(&job_path) else {
        return false;
    };
    if meta.len() > 256 * 1024 {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(&job_path) else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    let Some(digest) = parsed.get("identity_digest").and_then(|v| v.as_str()) else {
        return false;
    };
    let expected = checksum::sha256_hex(format!("pikpak:{file_id}:{gcid}").as_bytes());
    digest.eq_ignore_ascii_case(&expected)
}

fn collect_hosts_from_value(val: &serde_json::Value, out: &mut std::collections::BTreeSet<String>) {
    match val {
        serde_json::Value::String(s) => {
            if let Ok(url) = Url::parse(s.trim())
                && let Some(host) = url.host_str()
            {
                out.insert(host.trim_end_matches('.').to_ascii_lowercase());
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_hosts_from_value(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values() {
                collect_hosts_from_value(v, out);
            }
        }
        _ => {}
    }
}

/// 校验 `cloud.link` 返回的直链防止 SSRF：
/// 永久拒绝云元数据与未指定地址；仅允许公网 IP 或用户在该插件 `settings` 中亲自配置的实例主机；
/// 无代理模式下 DNS 解析失败或空结果按 fail-closed 拦截。
async fn validate_cloud_link_ssrf(
    url: &Url,
    configured_hosts: &std::collections::BTreeSet<String>,
    using_proxy: bool,
) -> Result<(), Stop> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Stop::failed(
            FailureKind::CloudApi,
            format!(
                "云离线直链仅允许 http/https 协议，已拦截 {}://",
                url.scheme()
            ),
        ));
    }
    let Some(raw_host) = url.host_str() else {
        return Err(Stop::failed(
            FailureKind::CloudApi,
            "云离线直链缺少主机名".to_owned(),
        ));
    };
    let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
    if matches!(
        host.as_str(),
        "metadata.google.internal" | "metadata.goog" | "metadata" | "instance-data"
    ) {
        return Err(Stop::failed(
            FailureKind::CloudApi,
            format!("已拦截云离线直链指向云元数据主机：{host}"),
        ));
    }
    let user_configured = configured_hosts.contains(&host);
    if !user_configured
        && (host == "localhost"
            || host.ends_with(".localhost")
            || host.ends_with(".internal")
            || host.ends_with(".local")
            || host.ends_with(".nip.io")
            || host.ends_with(".sslip.io")
            || host.ends_with(".xip.io"))
    {
        return Err(Stop::failed(
            FailureKind::CloudApi,
            format!("已拦截云离线直链指向未授权本机或内网域名：{host}"),
        ));
    }
    let unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    let check_ip = |ip: std::net::IpAddr| -> Result<(), Stop> {
        let canonical = match ip {
            std::net::IpAddr::V6(v6) => v6
                .to_ipv4_mapped()
                .map(std::net::IpAddr::V4)
                .unwrap_or(std::net::IpAddr::V6(v6)),
            v4 => v4,
        };
        let is_metadata_or_unspecified = match canonical {
            std::net::IpAddr::V4(v4) => v4.is_link_local() || v4.is_unspecified(),
            std::net::IpAddr::V6(v6) => {
                v6.is_unspecified() || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
        if is_metadata_or_unspecified {
            return Err(Stop::failed(
                FailureKind::CloudApi,
                format!("已拦截云离线直链指向链路本地或云元数据地址：{canonical}"),
            ));
        }
        let is_private_or_loopback = match canonical {
            std::net::IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_broadcast()
                    || v4.is_multicast()
                    || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64)
            }
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback() || v6.is_multicast() || (v6.segments()[0] & 0xfe00) == 0xfc00
            }
        };
        if is_private_or_loopback && !user_configured {
            return Err(Stop::failed(
                FailureKind::CloudApi,
                format!("已拦截云离线直链指向未授权内网或回环地址：{canonical}"),
            ));
        }
        Ok(())
    };
    if let Ok(ip) = unbracketed.parse::<std::net::IpAddr>() {
        return check_ip(ip);
    }
    if using_proxy {
        return Ok(());
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let addrs: Vec<_> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|err| {
            Stop::failed(
                FailureKind::Network,
                format!("云离线直链域名解析失败（{host}）：{err}"),
            )
        })?
        .collect();
    if addrs.is_empty() {
        return Err(Stop::failed(
            FailureKind::Network,
            format!("云离线直链域名未解析到可用地址：{host}"),
        ));
    }
    for addr in addrs {
        check_ip(addr.ip())?;
    }
    Ok(())
}

/// 按实际生效的代理配置解析访问 `url` 时是否经由代理（`Proxy::System` 须按 `system_proxy()` 实测，
/// 未命中系统代理时一律视作直连，绝不跳过 DNS SSRF 校验）。
fn effective_proxy_for_url(proxy: &Proxy, url: &Url) -> Result<Option<Url>, Stop> {
    super::resolve::proxy_url_for(proxy, url).map_err(|err| {
        Stop::failed(
            FailureKind::Network,
            format!("解析云离线代理配置失败：{err}"),
        )
    })
}

/// 预解并逐跳校验 `cloud.link` 返回的直链及 3xx 重定向链：
/// 使用与下载引擎一致的 `GET` + `Range: bytes=0-0` 方法做 fail-closed 逐跳校验，
/// 封堵 `HEAD`/`GET` 响应不一致、连接断开静默放行及 302 跳转至云元数据或未授权内网。
async fn resolve_and_verify_cloud_link(
    initial: &Url,
    initial_headers: &[(String, String)],
    proxy: &Proxy,
    configured_hosts: &std::collections::BTreeSet<String>,
    cancel: &CancellationToken,
) -> Result<(Url, Vec<(String, String)>), Stop> {
    let mut current = initial.clone();
    let mut headers = initial_headers.to_vec();

    const MAX_REDIRECTS: usize = 5;
    for hop in 0..=MAX_REDIRECTS {
        let hop_proxy = effective_proxy_for_url(proxy, &current)?;
        let using_proxy = hop_proxy.is_some();
        validate_cloud_link_ssrf(&current, configured_hosts, using_proxy).await?;

        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(15));
        if let Some(ref proxy_url) = hop_proxy {
            let reqwest_proxy = reqwest::Proxy::all(proxy_url.as_str()).map_err(|err| {
                Stop::failed(
                    FailureKind::Network,
                    format!("云离线直链代理配置无效：{err}"),
                )
            })?;
            builder = builder.proxy(reqwest_proxy);
        } else {
            builder = builder.no_proxy();
        }
        let client = builder.build().map_err(|err| {
            Stop::failed(
                FailureKind::Network,
                format!("初始化直链校验客户端失败：{err}"),
            )
        })?;

        let mut req = client
            .get(current.clone())
            .header(reqwest::header::RANGE, "bytes=0-0");
        for (name, value) in &headers {
            if name.eq_ignore_ascii_case("range") {
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                reqwest::header::HeaderValue::from_str(value),
            ) {
                req = req.header(hn, hv);
            }
        }
        let resp = tokio::select! {
            () = cancel.cancelled() => return Err(Stop::Paused),
            res = req.send() => res,
        }
        .map_err(|err| Stop::failed(FailureKind::Network, format!("云离线直链预检失败：{err}")))?;
        let status = resp.status();
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_REDIRECTS {
                return Err(Stop::failed(
                    FailureKind::CloudApi,
                    "云离线直链重定向次数超过 5 次上限".to_owned(),
                ));
            }
            let Some(location) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return Err(Stop::failed(
                    FailureKind::CloudApi,
                    "云离线直链返回重定向但缺少 Location 头".to_owned(),
                ));
            };
            let next = current.join(location).map_err(|err| {
                Stop::failed(
                    FailureKind::CloudApi,
                    format!("云离线直链重定向目标不合法：{err}"),
                )
            })?;
            let same_origin = next.scheme() == current.scheme()
                && next.host_str() == current.host_str()
                && next.port_or_known_default() == current.port_or_known_default();
            if !same_origin {
                headers.retain(|(name, _)| {
                    !matches!(
                        name.to_ascii_lowercase().as_str(),
                        "authorization" | "cookie" | "proxy-authorization"
                    )
                });
            }
            current = next;
            continue;
        }
        return Ok((current, headers));
    }
    Ok((current, headers))
}

fn resolve_plugin_proxy(proxy: &Proxy) -> Option<Url> {
    match proxy {
        Proxy::Url(url) => Some(url.clone()),
        Proxy::Direct | Proxy::System => None,
    }
}

fn plugin_error_transient(err: &PluginError) -> bool {
    matches!(
        err,
        PluginError::Network(_)
            | PluginError::Connection { .. }
            | PluginError::RateLimited(_)
            | PluginError::TimedOut(_)
    )
}

fn failure_from_plugin(err: &PluginError) -> Failure {
    let kind = match err {
        PluginError::AccountRequired { .. } | PluginError::Login(_) => FailureKind::CloudLogin,
        PluginError::RateLimited(_) => FailureKind::Status(429),
        PluginError::Network(_) | PluginError::Connection { .. } | PluginError::TimedOut(_) => {
            FailureKind::Network
        }
        PluginError::Disk(_) => FailureKind::Disk,
        PluginError::Unsupported(_) => FailureKind::Unsupported,
        PluginError::Broken(_) | PluginError::Crashed(_) => FailureKind::Plugin,
        _ => FailureKind::CloudFailed,
    };
    Failure {
        kind,
        message: err.to_string(),
        detail: None,
    }
}

#[derive(Clone, Copy)]
struct Ctx<'a> {
    runner: &'a Arc<Runner>,
    account_id: Option<&'a str>,
    proxy: &'a Proxy,
    plugin_proxy: Option<&'a Url>,
    configured_hosts: &'a std::collections::BTreeSet<String>,
    cancel: &'a CancellationToken,
    speed_limit: &'a tokio::sync::watch::Receiver<Option<std::num::NonZeroU64>>,
    leftovers: &'a Mutex<Vec<Leftover>>,
}

#[derive(Debug, Clone, Copy)]
struct Position {
    id: TaskId,
    index: usize,
    count: usize,
    done: u64,
    total: u64,
    received: u64,
}

enum Stop {
    Queued,
    Paused,
    Failed(Failure),
}

impl Stop {
    fn failed(kind: FailureKind, message: String) -> Stop {
        Stop::Failed(Failure {
            kind,
            message,
            detail: None,
        })
    }

    fn plugin(error: PluginError) -> Stop {
        match error {
            PluginError::Cancelled => Stop::Paused,
            other => Stop::Failed(failure_from_plugin(&other)),
        }
    }

    fn core(error: hs_m3u8_core::Error) -> Stop {
        match error {
            hs_m3u8_core::Error::Cancelled => Stop::Paused,
            error => Stop::Failed(Failure::of(&error)),
        }
    }

    fn store(error: Error) -> Stop {
        Stop::failed(FailureKind::Disk, error.to_string())
    }
}

async fn until<T>(cancel: &CancellationToken, future: impl Future<Output = T>) -> Result<T, Stop> {
    cancel.run_until_cancelled(future).await.ok_or(Stop::Paused)
}

/// 文件在内容的根 `root` 下的位置：`path` 为空时就是根。
pub(super) fn output_of(root: &Path, path: &str) -> PathBuf {
    if path.is_empty() {
        root.to_path_buf()
    } else {
        path.split('/')
            .fold(root.to_path_buf(), |dir, part| dir.join(part))
    }
}

async fn exists(path: &Path) -> Result<bool, Failure> {
    tokio::fs::try_exists(path).await.map_err(|error| Failure {
        kind: FailureKind::Disk,
        message: format!("查不了 {}：{error}", path.display()),
        detail: None,
    })
}

fn unresumable(error: &hs_m3u8_core::Error) -> bool {
    matches!(
        error,
        hs_m3u8_core::Error::WorkDir {
            problem: WorkDirProblem::FileChanged | WorkDirProblem::SourceUnverified,
            ..
        }
    )
}

fn link_rejected(error: &hs_m3u8_core::Error) -> bool {
    match error {
        hs_m3u8_core::Error::Http {
            kind: HttpErrorKind::Status(status),
            ..
        } => matches!(status, 401 | 403 | 410),
        hs_m3u8_core::Error::NotExpected { .. } => true,
        _ => false,
    }
}

/// 新建云离线任务时的规格：从磁力 `dn` 或 eD2k 文件名提取显示标题。
pub(super) fn draft_spec(spec: CloudSpec, url: Url) -> TaskSpec {
    let name = if url.scheme() == "magnet" {
        url.query_pairs()
            .find(|(key, _)| key == "dn")
            .map(|(_, name)| naming::clean_title(&name))
            .unwrap_or_default()
    } else if url.scheme() == "ed2k" {
        // ed2k://|file|<文件名>|<大小>|<哈希>|/
        let parts: Vec<&str> = url.as_str().split('|').collect();
        parts
            .get(2)
            .map(|raw| {
                let decoded = percent_encoding::percent_decode_str(raw).decode_utf8_lossy();
                naming::clean_title(&decoded)
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    let title = if name.is_empty() {
        match url.scheme() {
            "ed2k" => "eD2k 云离线".to_owned(),
            _ => "云离线任务".to_owned(),
        }
    } else {
        name
    };
    TaskSpec {
        title,
        url,
        headers: Vec::new(),
        source_page: None,
        source_browser: None,
        kind: crate::Kind::Cloud(spec),
    }
}

/// 云离线任务的结束状态。
pub(super) fn ending(outcome: Outcome) -> (Status, Option<crate::Finished>) {
    match outcome {
        Outcome::Finished(bytes) => (Status::Done, Some(crate::Finished::files(bytes))),
        Outcome::Queued => {
            unreachable!("Outcome::Queued 在 track_cloud 单独入队处理，不走结束事件")
        }
        Outcome::Paused => (Status::Paused, None),
        Outcome::Failed(failure) => (Status::Failed(failure), None),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    #[tokio::test]
    async fn cloud_link_ssrf_blocks_metadata_private_loopback_and_unresolvable_dns() {
        let empty = BTreeSet::new();
        for bad in [
            "ftp://example.com/file.bin",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://metadata/latest/meta-data/",
            "http://instance-data/latest/",
            "http://localhost/file.bin",
            "http://sub.localhost/file.bin",
            "http://service.internal/file.bin",
            "http://nas.local/file.bin",
            "http://169.254.169.254.nip.io/file.bin",
            "http://127.0.0.1.sslip.io/file.bin",
            "http://10.0.0.1.xip.io/file.bin",
            "http://169.254.169.254/latest/meta-data/",
            "http://0.0.0.0/file.bin",
            "http://127.0.0.1:8080/file.bin",
            "http://10.0.0.5/file.bin",
            "http://100.64.0.1/file.bin",
            "http://[::1]/file.bin",
            "http://[::]/file.bin",
            "http://[fe80::1]/file.bin",
            "http://[fc00::1]/file.bin",
            "http://[::ffff:169.254.169.254]/file.bin",
            "http://[::ffff:127.0.0.1]/file.bin",
        ] {
            let url = Url::parse(bad).unwrap();
            assert!(
                validate_cloud_link_ssrf(&url, &empty, false).await.is_err(),
                "未授权直链必须被拦截：{bad}"
            );
        }

        // 无代理模式下不存在域名 DNS 解析失败必须 fail-closed
        let unresolvable = Url::parse("https://nonexistent.invalid/file.bin").unwrap();
        assert!(
            validate_cloud_link_ssrf(&unresolvable, &empty, false)
                .await
                .is_err()
        );
        // 经代理时允许未在本机 DNS 解析的公网域名，但仍强制拦截元数据与内网后缀
        assert!(
            validate_cloud_link_ssrf(&unresolvable, &empty, true)
                .await
                .is_ok()
        );
        assert!(
            validate_cloud_link_ssrf(
                &Url::parse("http://admin.internal/x").unwrap(),
                &empty,
                true
            )
            .await
            .is_err()
        );

        // 用户显式配置的回环主机放行，但云元数据 IP 即便配置也永久拒绝
        let mut configured = BTreeSet::new();
        configured.insert("127.0.0.1".to_owned());
        configured.insert("169.254.169.254".to_owned());
        assert!(
            validate_cloud_link_ssrf(
                &Url::parse("http://127.0.0.1:9000/ok.bin").unwrap(),
                &configured,
                false
            )
            .await
            .is_ok()
        );
        assert!(
            validate_cloud_link_ssrf(
                &Url::parse("http://169.254.169.254/latest").unwrap(),
                &configured,
                false
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn resolve_and_verify_cloud_link_blocks_302_to_metadata_loops_and_strips_cross_origin_auth()
     {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..16 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let resp = match path {
                        "/to-meta" => "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest\r\nContent-Length: 0\r\n\r\n".to_owned(),
                        "/no-loc" => "HTTP/1.1 302 Found\r\nContent-Length: 0\r\n\r\n".to_owned(),
                        "/loop" => format!("HTTP/1.1 302 Found\r\nLocation: http://{addr}/loop\r\nContent-Length: 0\r\n\r\n"),
                        "/to-ok" => format!("HTTP/1.1 302 Found\r\nLocation: http://localhost:{}/final\r\nContent-Length: 0\r\n\r\n", addr.port()),
                        "/final" => "HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\n\r\nA".to_owned(),
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_owned(),
                    };
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mut configured = BTreeSet::new();
        configured.insert("127.0.0.1".to_owned());
        configured.insert("localhost".to_owned());
        let cancel = CancellationToken::new();
        let headers = vec![
            ("Authorization".to_owned(), "Bearer secret".to_owned()),
            ("Cookie".to_owned(), "sid=abc".to_owned()),
            ("X-Custom".to_owned(), "keep".to_owned()),
            ("Range".to_owned(), "bytes=0-10".to_owned()),
        ];

        // 1. 302 跳转至云元数据 IP 被硬拦截
        let err_meta = resolve_and_verify_cloud_link(
            &Url::parse(&format!("http://{addr}/to-meta")).unwrap(),
            &headers,
            &Proxy::Direct,
            &configured,
            &cancel,
        )
        .await;
        assert!(err_meta.is_err(), "302 指向云元数据必须失败");

        // 2. 302 缺少 Location 头 fail-closed
        let err_noloc = resolve_and_verify_cloud_link(
            &Url::parse(&format!("http://{addr}/no-loc")).unwrap(),
            &headers,
            &Proxy::Direct,
            &configured,
            &cancel,
        )
        .await;
        assert!(err_noloc.is_err());

        // 3. 重定向超过 5 次上限报错
        let err_loop = resolve_and_verify_cloud_link(
            &Url::parse(&format!("http://{addr}/loop")).unwrap(),
            &headers,
            &Proxy::Direct,
            &configured,
            &cancel,
        )
        .await;
        assert!(err_loop.is_err());

        // 4. 跨主机合法重定向剥离 Authorization / Cookie，保留普通头
        let Ok((final_url, final_headers)) = resolve_and_verify_cloud_link(
            &Url::parse(&format!("http://{addr}/to-ok")).unwrap(),
            &headers,
            &Proxy::Direct,
            &configured,
            &cancel,
        )
        .await
        else {
            panic!("合法跨主机跳转应通过");
        };
        assert_eq!(final_url.path(), "/final");
        assert!(
            !final_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization")
                    || k.eq_ignore_ascii_case("cookie")),
            "跨源重定向必须剥离敏感认证头"
        );
        assert!(final_headers.iter().any(|(k, _)| k == "X-Custom"));

        server.abort();
    }

    #[test]
    fn cloud_identity_host_collection_and_error_mapping_cover_edge_cases() {
        let dir =
            std::env::temp_dir().join(format!("solen-cloud-unit-ident-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let file = CloudFile {
            id: "fid-1".to_owned(),
            path: "sub/a.bin".to_owned(),
            size: 1024,
            checksum_algo: Some(ChecksumAlgorithm::Gcid),
            gcid: "AABBCC".to_owned(),
            fetched: false,
            done: false,
            skipped: false,
        };
        assert_eq!(cloud_file_identity(&file, &dir), "cloud:fid-1:AABBCC");

        let digest = checksum::sha256_hex(b"pikpak:fid-1:AABBCC");
        std::fs::write(
            dir.join("job.json"),
            serde_json::to_vec(&serde_json::json!({ "identity_digest": digest })).unwrap(),
        )
        .unwrap();
        assert_eq!(cloud_file_identity(&file, &dir), "pikpak:fid-1:AABBCC");
        let _ = std::fs::remove_dir_all(&dir);

        let mut no_hash_file = file.clone();
        no_hash_file.gcid.clear();
        assert_eq!(
            cloud_file_identity(&no_hash_file, Path::new("/nonexistent")),
            "cloud:fid-1:1024"
        );

        let mut hosts = BTreeSet::new();
        collect_hosts_from_value(
            &serde_json::json!({
                "endpoint": "https://NAS.Example.Local.:8443/api",
                "mirrors": ["http://127.0.0.1:9999/x", "not-a-url", 42]
            }),
            &mut hosts,
        );
        assert!(hosts.contains("nas.example.local"));
        assert!(hosts.contains("127.0.0.1"));

        assert!(plugin_error_transient(&PluginError::Network("net".into())));
        assert!(plugin_error_transient(&PluginError::RateLimited(
            "429".into()
        )));
        assert!(!plugin_error_transient(&PluginError::Unsupported(
            "u".into()
        )));

        assert_eq!(
            failure_from_plugin(&PluginError::Login("need login".into())).kind,
            FailureKind::CloudLogin
        );
        assert_eq!(
            failure_from_plugin(&PluginError::RateLimited("429".into())).kind,
            FailureKind::Status(429)
        );
        assert_eq!(
            failure_from_plugin(&PluginError::TimedOut(30)).kind,
            FailureKind::Network
        );
        assert_eq!(
            failure_from_plugin(&PluginError::Disk("d".into())).kind,
            FailureKind::Disk
        );
        assert_eq!(
            failure_from_plugin(&PluginError::Unsupported("u".into())).kind,
            FailureKind::Unsupported
        );
        assert_eq!(
            failure_from_plugin(&PluginError::Broken("b".into())).kind,
            FailureKind::Plugin
        );
        assert_eq!(
            failure_from_plugin(&PluginError::Other("o".into())).kind,
            FailureKind::CloudFailed
        );

        assert_eq!(output_of(Path::new("/dl"), ""), PathBuf::from("/dl"));
        assert_eq!(
            output_of(Path::new("/dl"), "a/b.bin"),
            PathBuf::from("/dl/a/b.bin")
        );

        let ed2k_url = crate::intake::parse_ed2k_url(
            "ed2k://|file|My%20Movie.mkv|1024|0123456789abcdef0123456789abcdef|/",
        )
        .unwrap();
        let spec = draft_spec(
            CloudSpec {
                provider: crate::CloudProvider::Plugin,
                plugin: Some("demo".to_owned()),
                user: "u".to_owned(),
                job: None,
                before: None,
                folder: PathBuf::from("/dl"),
                root: None,
            },
            ed2k_url,
        );
        assert_eq!(spec.title, "My Movie.mkv");
    }
}
