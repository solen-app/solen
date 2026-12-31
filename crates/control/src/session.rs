//! 一个连接：先鉴权，之后一边转发事件、一边照请求做。
//!
//! 收发分开：主循环只把要发的放进 [`Queue`]，写的任务逐条发，客户端收得慢不拖住主循环。每个答复之前先转发到那一刻为止
//! 的事件，所以答复里的内容不会比已收到的事件旧，之后的事件都接在它后面。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message, WebSocket};
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, SplitSink};
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use hs_m3u8_core::hls::Preference as Tracks;
use hs_m3u8_core::{Probe, Proxy, Url};
use serde_json::{Value, json};
use solen_app::web::Preference;
use solen_app::{
    Accept, Answer, BatchId, BatchItemId, BatchSource, CloudProvider, Error, Events, FailureKind,
    Handle, Offer, Recognized, Seeding, Setting, Stage, SubmitOutcome, TaskId, Theme,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::timeout;

use crate::call::{self, Call};
use crate::queue::{Full, Queue};
use crate::rpc::{self, Fault};
use crate::wire::{self, Notice};
use crate::{Host, PROTOCOL, Quitting};

/// 连上后多久之内要通过鉴权。
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// 发一条消息最多等客户端多久。
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// 关闭时发完已有的消息最多等多久。
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// 在做与答复还没发出的请求合计最多多少条，到了就先不收新的。
const MAX_REQUESTS: usize = 16;

/// 各连接共用的。
pub struct Context {
    pub handle: Handle,
    pub host: Arc<dyn Host>,
    pub token: String,
    /// 设置里没设过保存目录时用的
    pub folder: PathBuf,
    /// 应用数据根目录（用于 Native Messaging 注册与校验）
    pub data_dir: PathBuf,
    /// 通过了鉴权的连接各占一个
    pub slots: Arc<Semaphore>,
    /// 通过了鉴权的连接数
    pub connected: watch::Sender<usize>,
}

/// 在连接数里占一个，释放即减掉。
struct Connected<'a>(&'a watch::Sender<usize>);

impl<'a> Connected<'a> {
    fn new(count: &'a watch::Sender<usize>) -> Self {
        count.send_modify(|count| *count += 1);
        Connected(count)
    }
}

impl Drop for Connected<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

/// 管一个连接到它断开，或 `stopped` 变为真；`place` 为它没通过鉴权时占的名额。
pub async fn run(
    mut socket: WebSocket,
    context: Arc<Context>,
    mut stopped: watch::Receiver<bool>,
    place: Arc<OwnedSemaphorePermit>,
) {
    let authorized = tokio::select! {
        authorized = timeout(AUTH_TIMEOUT, authorize(&mut socket, &context)) => authorized,
        _ = stopped.wait_for(|stopped| *stopped) => return,
    };
    // 没通过、超时或断开了：随 `socket` 释放断开
    let Ok(Some((mut events, _slot))) = authorized else {
        return;
    };
    drop(place);
    let _connected = Connected::new(&context.connected);
    let (sink, mut incoming) = socket.split();
    let queue = Arc::new(Queue::default());
    let mut writer = tokio::spawn(write(sink, queue.clone()));
    let mut working: FuturesUnordered<BoxFuture<'static, Working>> = FuturesUnordered::new();
    loop {
        let reading = working.len() + queue.replies() < MAX_REQUESTS;
        let kept = tokio::select! {
            // 做完了的先答复：退出的答复要赶在连接关闭之前放进队列
            biased;
            Some((id, result)) = working.next() => {
                let before = events.len();
                answer(&queue, &mut events, &context.handle, id.as_ref(), result, before)
            }
            _ = stopped.wait_for(|stopped| *stopped) => break,
            _ = &mut writer => return,
            event = events.recv() => match event {
                Some(event) => forward(&queue, &event, effective_language(&context.handle)),
                None => break,
            },
            message = incoming.next(), if reading => match message {
                Some(Ok(Message::Text(text))) => {
                    receive(&text, &context, &queue, &mut events, &working)
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => Ok(()),
                // 断开了、消息过大，或不是文字
                Some(Ok(Message::Binary(_) | Message::Close(_)) | Err(_)) | None => break,
            },
            () = queue.replied(), if !reading => Ok(()),
        };
        if let Err(Full) = kept {
            // 客户端收得太慢：缺了事件就对不上了，断开让它重连后重新取
            writer.abort();
            return;
        }
    }
    queue.close();
    if timeout(DRAIN_TIMEOUT, &mut writer).await.is_err() {
        writer.abort();
    }
}

/// 做完了的请求：编号（不用答复时为 None）与结果。
type Working = (Option<Value>, Result<Value, Fault>);

/// 报出协议版本，等客户端的第一条；是对的令牌、连接数没满时占一个名额，订阅事件并答复。没通过时说明原因，返回 None。
async fn authorize(
    socket: &mut WebSocket,
    context: &Context,
) -> Option<(Events, OwnedSemaphorePermit)> {
    let hello = json!({ "protocol": PROTOCOL, "version": env!("CARGO_PKG_VERSION") });
    let hello = rpc::notification("hello", &hello);
    socket.send(Message::Text(hello.into())).await.ok()?;
    let text = loop {
        match socket.recv().await?.ok()? {
            Message::Text(text) => break text,
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Binary(_) | Message::Close(_) => return None,
        }
    };
    let (id, result) = match rpc::parse(&text) {
        Ok(request) => {
            let allowed = if request.method == "auth" {
                call::read::<call::Auth>(request.params).and_then(|auth| {
                    if !same(&auth.token, &context.token) {
                        return Err(Fault::unauthorized("令牌不对"));
                    }
                    let slot = context.slots.clone().try_acquire_owned();
                    slot.map_err(|_| Fault::full())
                })
            } else {
                Err(Fault::unauthorized("第一条请求应为 auth"))
            };
            (request.id, allowed)
        }
        Err(unread) => (Some(unread.id), Err(unread.fault)),
    };
    // 订阅在答复之前：客户端收到答复后发生的事件都收得到
    let (result, entered) = match result {
        Ok(slot) => (Ok(json!({})), Some((context.handle.subscribe(), slot))),
        Err(fault) => (Err(fault), None),
    };
    if let Some(id) = id {
        let reply = rpc::reply(&id, result);
        socket.send(Message::Text(reply.into())).await.ok()?;
    }
    entered
}

/// 两个令牌相同；用时与从第几位起不同无关。
fn same(given: &str, token: &str) -> bool {
    given.len() == token.len()
        && given
            .bytes()
            .zip(token.bytes())
            .fold(0, |differs, (a, b)| std::hint::black_box(differs | (a ^ b)))
            == 0
}

async fn write(mut sink: SplitSink<WebSocket, Message>, queue: Arc<Queue>) {
    while let Some(text) = queue.next().await {
        let sent = timeout(SEND_TIMEOUT, sink.send(Message::Text(text.into()))).await;
        // 断开了，或客户端一直不收
        if !matches!(sent, Ok(Ok(()))) {
            return;
        }
    }
    // 对方先断开时关不成
    let _closed = sink.close().await;
}

fn forward(queue: &Queue, event: &solen_app::Event, lang: solen_app::Language) -> Result<(), Full> {
    match wire::event(event, lang) {
        Notice::Progress(id, params) => {
            queue.progress(id, rpc::notification("task.progress", &params))
        }
        Notice::Plain {
            task,
            method,
            params,
        } => queue.event(task, rpc::notification(method, &params)),
        Notice::Nothing => Ok(()),
    }
}

/// 先转发队列里的前 `before` 个事件，再答复。
fn answer(
    queue: &Queue,
    events: &mut Events,
    handle: &Handle,
    id: Option<&Value>,
    result: Result<Value, Fault>,
    before: usize,
) -> Result<(), Full> {
    let lang = effective_language(handle);
    for _ in 0..before {
        let event = events
            .try_recv()
            .expect("只有这里取事件，数过的都还在队列里");
        forward(queue, &event, lang)?;
    }
    if let Some(id) = id {
        queue.reply(rpc::reply(id, result));
    }
    Ok(())
}

/// 收到一条请求：随即做完的当场答复，要等的放进 `working`。
fn receive(
    text: &str,
    context: &Context,
    queue: &Queue,
    events: &mut Events,
    working: &FuturesUnordered<BoxFuture<'static, Working>>,
) -> Result<(), Full> {
    let request = match rpc::parse(text) {
        Ok(request) => request,
        Err(unread) => {
            queue.reply(rpc::reply(&unread.id, Err(unread.fault)));
            return Ok(());
        }
    };
    let id = request.id.clone();
    let done = Call::parse(request).and_then(|call| {
        // 读写存储可能要等盘
        tokio::task::block_in_place(|| execute(call, context, events))
    });
    match done {
        Ok(Done::Now(value)) => {
            let before = events.len();
            answer(
                queue,
                events,
                &context.handle,
                id.as_ref(),
                Ok(value),
                before,
            )
        }
        Ok(Done::Snapshot(value, before)) => answer(
            queue,
            events,
            &context.handle,
            id.as_ref(),
            Ok(value),
            before,
        ),
        Ok(Done::Later(result)) => {
            working.push(async move { (id, result.await) }.boxed());
            Ok(())
        }
        Err(fault) => {
            let before = events.len();
            answer(
                queue,
                events,
                &context.handle,
                id.as_ref(),
                Err(fault),
                before,
            )
        }
    }
}

enum Done {
    Now(Value),
    /// 某一刻的内容，与排在那一刻之前的事件个数
    Snapshot(Value, usize),
    Later(BoxFuture<'static, Result<Value, Fault>>),
}

/// 等服务里的一个任务做完。
fn later<T: Send + 'static>(
    task: impl Future<Output = Result<Result<T, Error>, tokio::task::JoinError>> + Send + 'static,
    value: impl FnOnce(T) -> Value + Send + 'static,
) -> Done {
    Done::Later(
        async move {
            match task.await {
                Ok(result) => Ok(value(result?)),
                Err(error) => Err(Fault::internal(error.to_string())),
            }
        }
        .boxed(),
    )
}

fn execute(call: Call, context: &Context, events: &Events) -> Result<Done, Fault> {
    let handle = &context.handle;
    Ok(match call {
        Call::List => {
            let lang = effective_language(handle);
            let (tasks, before) = handle.snapshot(events)?;
            let tasks: Vec<Value> = tasks.iter().map(|s| wire::snapshot(s, lang)).collect();
            Done::Snapshot(json!({ "tasks": tasks }), before)
        }
        Call::Get(call::Id { id }) => {
            let lang = effective_language(handle);
            let (tasks, before) = handle.snapshot(events)?;
            let task = tasks
                .iter()
                .find(|snapshot| snapshot.task.id == TaskId(id))
                .ok_or(Error::NotFound(TaskId(id)))?;
            Done::Snapshot(json!({ "task": wire::snapshot(task, lang) }), before)
        }
        Call::Paste(call::Paste {
            text,
            folder,
            proxy,
            postprocess_preset,
            postprocess,
        }) => {
            let binding = parse_postprocess_binding(postprocess_preset, postprocess)?;
            paste(context, &text, folder, proxy.as_deref(), binding)?
        }
        Call::Add(call::AddTaskParam {
            url,
            headers,
            folder,
            proxy,
            filename,
            postprocess_preset,
            postprocess,
        }) => {
            let binding = parse_postprocess_binding(postprocess_preset, postprocess)?;
            add_single_task(
                context,
                &url,
                headers,
                folder,
                proxy.as_deref(),
                filename,
                binding,
            )?
        }
        Call::SetTaskPostprocess(call::SetTaskPostprocessParam {
            id,
            postprocess_preset,
            postprocess,
        }) => {
            let binding = parse_postprocess_binding(postprocess_preset, postprocess)?
                .unwrap_or(solen_app::TaskPostprocessBinding::Auto);
            handle
                .set_task_postprocess_binding(TaskId(id), binding)
                .map_err(Fault::from)?;
            Done::Now(json!({}))
        }
        Call::SetProxy(call::SetProxy { id, proxy }) => {
            handle.set_task_proxy(TaskId(id), task_proxy(&proxy)?)?;
            Done::Now(json!({}))
        }
        Call::BindCloudPlugin(call::BindCloudPlugin {
            id,
            plugin_id,
            account_id,
        }) => {
            let lang = effective_language(handle);
            let updated =
                handle.bind_cloud_plugin(TaskId(id), &plugin_id, account_id.as_deref())?;
            Done::Now(json!({ "task": wire::task(&updated, lang) }))
        }
        Call::Choose(call::Choose { id, mut answer }) => {
            let id = TaskId(id);
            let name = match &mut answer {
                call::Answer::Hls { name, .. }
                | call::Answer::FlvLive { name, .. }
                | call::Answer::Web { name, .. }
                | call::Answer::Paired { name, .. }
                | call::Answer::Files { name, .. }
                | call::Answer::File { name, .. } => name.take(),
                _ => None,
            };
            let answer = chosen(handle, id, answer)?;
            if let Some(name) = name {
                handle.choose_named(id, answer, name)?;
            } else {
                handle.choose(id, answer)?;
            }
            Done::Now(json!({}))
        }
        Call::ListAppendableSubtitles(call::Id { id }) => {
            let task = handle.probe_appendable_subtitles(TaskId(id));
            Done::Later(Box::pin(async move {
                let tracks = task
                    .await
                    .map_err(|_| Fault::internal("探测可补字幕任务意外终止"))??;
                Ok(json!({ "tracks": tracks }))
            }))
        }
        Call::AppendSubtitles(call::AppendSubtitlesParam {
            id,
            subtitles,
            delivery,
        }) => {
            let task = handle.append_subtitles(
                TaskId(id),
                solen_app::AppendSubtitles {
                    subtitles,
                    delivery: delivery.into(),
                },
            );
            let lang = effective_language(handle);
            Done::Later(Box::pin(async move {
                let outcome = task
                    .await
                    .map_err(|_| Fault::internal("补字幕任务意外终止"))??;
                Ok(json!({
                    "subtitleFiles": outcome.subtitle_files,
                    "cues": outcome.cues,
                    "discardedCues": outcome.discarded_cues,
                    "task": wire::task(&outcome.task, lang),
                }))
            }))
        }
        Call::Act(call::Act { id, action }) => act(handle, TaskId(id), action)?,
        Call::SetHeaders(call::SetHeaders { id, headers }) => {
            let id = TaskId(id);
            // 手里有可选项的任务换了请求头即从头准备，其余的留到下次继续时用
            if matches!(handle.stage(id)?, Some(Stage::Asking(_))) {
                handle.choose(id, Answer::Headers(headers))?;
            } else {
                handle.set_headers(id, headers)?;
            }
            Done::Now(json!({}))
        }
        Call::SetExpectedChecksum(call::SetExpectedChecksum {
            id,
            expected_checksum,
        }) => {
            handle.set_expected_checksum(TaskId(id), expected_checksum)?;
            Done::Now(json!({}))
        }
        Call::ReplaceSource(call::ReplaceSource {
            id,
            source,
            strict_full,
        }) => {
            let lang = effective_language(handle);
            let input = match source {
                call::ReplaceSourceParam::SourcePage {} => solen_app::ReplaceInput::FromSourcePage,
                call::ReplaceSourceParam::Plugin {} => solen_app::ReplaceInput::ReResolvePlugin,
                call::ReplaceSourceParam::Paste { text } => solen_app::ReplaceInput::Pasted(text),
            };
            later(
                handle.replace_source_with_options(TaskId(id), input, strict_full),
                move |outcome| wire::replace_outcome(&outcome, lang),
            )
        }
        Call::RedownloadUnconfirmed(call::Id { id }) => {
            let at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|since| i64::try_from(since.as_secs()).ok())
                .ok_or_else(|| Fault::internal("系统时间不对"))?;
            later(
                handle.redownload_unconfirmed(TaskId(id), at),
                |new_task| json!({ "id": new_task.id.0 }),
            )
        }
        Call::DismissUnconfirmed(call::Id { id }) => {
            handle.dismiss_unconfirmed(TaskId(id))?;
            Done::Now(json!({}))
        }
        Call::Reorder(call::Reorder { id, before }) => {
            handle.move_in_queue(TaskId(id), before.map(TaskId))?;
            Done::Now(json!({}))
        }
        Call::SetSpeedLimit(call::SetSpeedLimit { id, limit }) => {
            handle.set_task_speed_limit(TaskId(id), limit)?;
            Done::Now(json!({}))
        }
        Call::SetTaskSchedule(call::SetTaskSchedule { id, start_at }) => {
            let lang = effective_language(handle);
            let task = handle.set_task_schedule(TaskId(id), start_at)?;
            Done::Now(json!({ "task": wire::task(&task, lang) }))
        }
        Call::ScheduleStatus => {
            let effective = handle.effective_limits()?;
            let live_throttling_normal = handle.live_throttling_normal();
            let after_queue = handle.after_queue_state();
            Done::Now(json!({
                "effective": effective,
                "liveThrottlingNormal": live_throttling_normal,
                "afterQueue": after_queue,
            }))
        }
        Call::SetAfterQueue(call::SetAfterQueue { action }) => {
            let state = handle.set_after_queue_action(action);
            Done::Now(json!({ "afterQueue": state }))
        }
        Call::CancelAfterQueue => {
            let state = handle.cancel_after_queue_countdown();
            Done::Now(json!({ "afterQueue": state }))
        }
        Call::Diagnose(call::Id { id }) => {
            let lang = effective_language(handle);
            later(handle.diagnose(TaskId(id)), move |checks| {
                wire::checks(&checks, lang)
            })
        }
        Call::TorrentFiles(call::Id { id }) => {
            later(handle.torrent_files(TaskId(id)), move |files| {
                wire::torrent_files(&files)
            })
        }
        Call::SetTorrentFiles(call::SetTorrentFiles { id, wanted }) => {
            let lang = effective_language(handle);
            later(
                handle.set_torrent_files(TaskId(id), wanted),
                move |task| json!({ "task": wire::task(&task, lang) }),
            )
        }
        Call::SetTorrentOptions(call::SetTorrentOptions {
            id,
            sequential,
            prioritize_first_last,
        }) => {
            let lang = effective_language(handle);
            let task = handle.set_torrent_options(TaskId(id), sequential, prioritize_first_last)?;
            Done::Now(json!({ "task": wire::task(&task, lang) }))
        }
        Call::StreamUrl(call::StreamUrl { id, file_index }) => {
            let target = handle.stream_url(TaskId(id), file_index)?;
            Done::Now(json!({
                "url": target.url,
                "mime": target.mime,
                "totalBytes": target.total_bytes,
                "filename": target.filename,
            }))
        }
        Call::CheckNetwork => {
            let lang = effective_language(handle);
            let task = handle.check_network();
            Done::Later(
                async move {
                    match task.await {
                        Ok(Ok(report)) => Ok(wire::network_report(&report, lang)),
                        Ok(Err(error)) => Err(Fault::from(error)),
                        Err(error) => Err(Fault::internal(error.to_string())),
                    }
                }
                .boxed(),
            )
        }
        Call::Settings => Done::Now(wire::settings(&handle.settings()?)),
        Call::SetSettings(patch) => {
            configure(handle, *patch)?;
            Done::Now(json!({}))
        }
        Call::Plugins => {
            let plugins: Vec<Value> = handle.plugins().iter().map(wire::plugin_info).collect();
            let sites: Vec<Value> = handle
                .plugin_sites()
                .iter()
                .map(wire::site_choice)
                .collect();
            Done::Now(json!({ "plugins": plugins, "sites": sites }))
        }
        Call::PluginRepos => {
            let repos: Vec<Value> = handle
                .plugin_repos()
                .iter()
                .map(wire::plugin_repo)
                .collect();
            Done::Now(json!({ "repos": repos }))
        }
        Call::AddPluginRepo(call::PluginRepoParam { repository }) => {
            let host = handle.host_compat();
            later(handle.add_plugin_repo(&repository), move |(repo, index)| {
                json!({
                    "repo": wire::plugin_repo(&repo),
                    "index": wire::plugin_index(&index, &host),
                })
            })
        }
        Call::RemovePluginRepo(call::PluginRepoParam { repository }) => {
            handle.remove_plugin_repo(&repository)?;
            Done::Now(json!({}))
        }
        Call::PluginIndex(call::PluginIndex {
            refresh,
            repository,
        }) => {
            let host = handle.host_compat();
            later(
                handle.plugin_repo_index(repository, refresh),
                move |index| wire::plugin_index(&index, &host),
            )
        }
        Call::PluginIndexes(call::PluginIndexes { refresh }) => {
            let host = handle.host_compat();
            let task = handle.plugin_indexes(refresh);
            Done::Later(
                async move {
                    match task.await {
                        Ok(list) => {
                            let repos: Vec<Value> = list
                                .iter()
                                .map(|entry| wire::repo_index(entry, &host))
                                .collect();
                            Ok(json!({ "repos": repos }))
                        }
                        Err(error) => Err(Fault::internal(error.to_string())),
                    }
                }
                .boxed(),
            )
        }
        Call::InspectPlugin(from) => later(handle.inspect_plugin(from.into()), |info| {
            wire::inspection(&info)
        }),
        Call::InstallPlugin(call::InstallPlugin {
            id,
            from,
            permissions,
            sites,
        }) => {
            handle.install_plugin(&id, from.into(), Accept { permissions, sites })?;
            Done::Now(json!({}))
        }
        Call::UpdatePlugin(call::UpdatePlugin {
            id,
            permissions,
            sites,
        }) => {
            handle.update_plugin(&id, Accept { permissions, sites })?;
            Done::Now(json!({}))
        }
        Call::RollbackPlugin(call::PluginId { id }) => {
            handle.rollback_plugin(&id)?;
            Done::Now(json!({}))
        }
        Call::CancelPlugin(call::PluginId { id }) => {
            handle.cancel_plugin_job(&id);
            Done::Now(json!({}))
        }
        Call::SetPluginEnabled(call::SetPluginEnabled { id, enabled, sites }) => {
            handle.set_plugin_enabled(&id, enabled, &sites)?;
            Done::Now(json!({}))
        }
        Call::UninstallPlugin(call::PluginId { id }) => {
            handle.uninstall_plugin(&id)?;
            Done::Now(json!({}))
        }
        Call::SetPluginChannel(call::SetPluginChannel { id, channel }) => {
            handle.set_plugin_channel(&id, &channel)?;
            Done::Now(json!({}))
        }
        Call::SetPluginAutoUpdate(call::SetPluginAutoUpdate { id, auto_update }) => {
            handle.set_plugin_auto_update(&id, auto_update)?;
            Done::Now(json!({}))
        }
        Call::PluginOptions(call::PluginSettingKey { id, key }) => {
            later(handle.plugin_options(&id, &key), |items| {
                wire::option_items(&items)
            })
        }
        Call::SetPluginSetting(call::SetPluginSetting { id, key, value }) => {
            handle.set_plugin_setting(&id, &key, value)?;
            Done::Now(json!({}))
        }
        Call::SetPluginSite(call::SetPluginSite { host, plugin }) => {
            handle.set_site_plugin(&host, &plugin)?;
            Done::Now(json!({}))
        }
        Call::SetPluginDefaultAccount(call::PluginAccountParam { id, account_id }) => {
            handle.set_default_plugin_account(&id, &account_id)?;
            Done::Now(json!({}))
        }
        Call::LogoutPluginAccount(call::PluginAccountParam { id, account_id }) => {
            later(handle.logout_plugin_account(&id, &account_id), |()| {
                json!({})
            })
        }
        Call::BrowserStatus => {
            let statuses = match std::env::current_exe() {
                Ok(exe) => handle.refresh_browser_statuses(&exe, &context.data_dir),
                Err(_) => handle.browser_statuses(),
            };
            let sites = handle.active_extension_cookie_sites();
            Done::Now(wire::browser_statuses(&statuses, &sites))
        }
        Call::BrowserRegister(call::BrowserRegister { browser }) => {
            let exe = std::env::current_exe()
                .map_err(|error| Fault::internal(format!("找不到程序路径：{error}")))?;
            let statuses = match browser {
                Some(code) => {
                    let kind = solen_app::BrowserKind::parse(&code).ok_or_else(|| {
                        Fault::invalid_params(format!("unknown browser: {code}"))
                            .with_parameters(json!({"field": "browser"}))
                    })?;
                    handle.register_browser_host(kind, &exe, &context.data_dir)?
                }
                None => handle.register_browser_hosts(&exe, &context.data_dir),
            };
            let sites = handle.active_extension_cookie_sites();
            Done::Now(wire::browser_statuses(&statuses, &sites))
        }
        Call::BrowserClearCookies(call::BrowserClearCookies { site }) => {
            handle.clear_extension_cookies(site.as_deref());
            let statuses = handle.browser_statuses();
            let sites = handle.active_extension_cookie_sites();
            Done::Now(wire::browser_statuses(&statuses, &sites))
        }
        Call::Batches => {
            let (batches, before) = handle.batches_snapshot(events)?;
            let batches: Vec<Value> = batches.iter().map(wire::batch).collect();
            Done::Snapshot(json!({ "batches": batches }), before)
        }
        Call::GetBatch(call::Id { id }) => {
            let (batches, before) = handle.batches_snapshot(events)?;
            let batch = batches
                .iter()
                .find(|b| b.id == BatchId(id))
                .ok_or(Error::BatchNotFound(BatchId(id)))?;
            Done::Snapshot(json!({ "batch": wire::batch(batch) }), before)
        }
        Call::BatchPaste(call::BatchPaste {
            text,
            title,
            folder,
            preview_mixed,
        }) => batch_paste(context, &text, title, folder, preview_mixed)?,
        Call::BatchImportPaths(call::BatchImportPaths {
            paths,
            title,
            folder,
            preview_mixed,
        }) => batch_import_paths(context, paths, title, folder, preview_mixed)?,
        Call::RenameBatch(call::RenameBatch { id, title }) => {
            let batch = handle.rename_batch(BatchId(id), &title)?;
            Done::Now(json!({ "batch": wire::batch(&batch) }))
        }
        Call::SetBatchPreferences(patch) => {
            let batch = set_batch_preferences(handle, patch)?;
            Done::Now(json!({ "batch": wire::batch(&batch) }))
        }
        Call::SetBatchChecked(call::SetBatchChecked {
            id,
            item_ids,
            checked,
        }) => {
            let ids: Vec<BatchItemId> = item_ids.into_iter().map(BatchItemId).collect();
            let batch = handle.set_batch_checked(BatchId(id), &ids, checked)?;
            Done::Now(json!({ "batch": wire::batch(&batch) }))
        }
        Call::SetBatchItemOverride(patch) => {
            let batch = set_batch_item_override(handle, patch)?;
            Done::Now(json!({ "batch": wire::batch(&batch) }))
        }
        Call::PreviewBatchPlan(call::Id { id }) => {
            let preview = handle.preview_batch_submission(BatchId(id))?;
            Done::Now(json!({ "preview": wire::batch_submission_preview(&preview) }))
        }
        Call::StartBatch(call::Id { id }) => {
            let at = unix_seconds()?;
            later(
                handle.start_batch(BatchId(id), at),
                |batch| json!({ "batch": wire::batch(&batch) }),
            )
        }
        Call::BatchAct(act) => batch_act(handle, act)?,
        Call::BatchRules => {
            let rules = handle.batch_rules()?;
            Done::Now(json!({ "rules": rules.iter().map(wire::batch_rule).collect::<Vec<_>>() }))
        }
        Call::SaveBatchRule(req) => {
            let max_height = match req.max_height {
                None | Some(call::ItemMaxHeightPatch::Inherit) => None,
                Some(call::ItemMaxHeightPatch::Unlimited) => Some(None),
                Some(call::ItemMaxHeightPatch::Cap(h)) => Some(Some(h)),
            };
            let web_preference = req.web_preference.map(|pref| match pref {
                call::Preference::Compatible => Preference::Compatible,
                call::Preference::Quality => Preference::Quality,
            });
            let rule = solen_app::BatchRule {
                id: solen_app::BatchRuleId(req.id.unwrap_or(0)),
                name: req.name,
                host: req.host,
                media_kind: req.media_kind,
                extension: req.extension,
                max_height,
                web_preference,
                audio_only: req.audio_only,
                subfolder: req.subfolder,
                auto_categorize: req.auto_categorize,
                naming_template: req.naming_template,
            };
            let saved = handle.save_batch_rule(rule)?;
            Done::Now(json!({ "rule": wire::batch_rule(&saved) }))
        }
        Call::DeleteBatchRule(call::Id { id }) => {
            handle.delete_batch_rule(solen_app::BatchRuleId(id))?;
            Done::Now(json!({}))
        }
        Call::ExportDiagnostics(call::ExportDiagnostics { path }) => {
            let dest = match path {
                Some(path) => path,
                None => default_or_folder(context, None)?
                    .join(solen_app::default_diagnostics_filename()),
            };
            let handle = handle.clone();
            let diag_ctx = context.host.diagnostics_context();
            let task =
                tokio::task::spawn_blocking(move || handle.export_diagnostics(&dest, diag_ctx));
            Done::Later(
                async move {
                    match task.await {
                        Ok(Ok(report)) => Ok(json!({
                            "path": report.path,
                            "bytes": report.bytes,
                            "entries": report.entries,
                            "crashLogs": report.crash_logs,
                            "failedTasks": report.failed_tasks,
                        })),
                        Ok(Err(error)) => Err(Fault::from(error)),
                        Err(error) => Err(Fault::internal(error.to_string())),
                    }
                }
                .boxed(),
            )
        }
        Call::WorkspaceCapabilities => Done::Now(wire::workspace_capabilities(
            handle.workspace_capabilities(),
        )),
        Call::PasteInspect(req) => later(handle.inspect_paste(&req.text, req.plugin_id), |res| {
            wire::paste_resolution(&res)
        }),
        Call::PlacesSidebar => Done::Now(wire::places_sidebar(&handle.places_sidebar()?)),
        Call::PinPlace(req) => {
            let target_kind = solen_app::PlaceTargetKind::parse(&req.target_kind)
                .ok_or_else(|| Fault::invalid_params("targetKind must be storage or generic"))?;
            let icon_kind = match req.icon_kind.as_deref() {
                Some(raw) => solen_app::PlaceIconKind::parse(raw)
                    .ok_or_else(|| Fault::invalid_params("invalid iconKind"))?,
                None => solen_app::PlaceIconKind::default(),
            };
            let pinned = handle.pin_place(solen_app::NewPinnedPlace {
                plugin_id: req.plugin_id,
                account_id: req.account_id,
                target_kind,
                root: req.root,
                path_or_target: req.path_or_target,
                title: req.title,
                subtitle: req.subtitle,
                icon_kind,
            })?;
            Done::Now(json!({ "place": wire::pinned_place(&pinned) }))
        }
        Call::UnpinPlace(call::Id { id }) => {
            handle.unpin_place(id)?;
            Done::Now(json!({}))
        }
        Call::RecordRecentPlace(req) => {
            let target_kind = solen_app::PlaceTargetKind::parse(&req.target_kind)
                .ok_or_else(|| Fault::invalid_params("targetKind must be storage or generic"))?;
            let icon_kind = match req.icon_kind.as_deref() {
                Some(raw) => solen_app::PlaceIconKind::parse(raw)
                    .ok_or_else(|| Fault::invalid_params("invalid iconKind"))?,
                None => solen_app::PlaceIconKind::default(),
            };
            let recent = handle.record_recent_place(solen_app::NewRecentPlace {
                plugin_id: req.plugin_id,
                target_kind,
                root: req.root,
                path_or_target: req.path_or_target,
                title: req.title,
                subtitle: req.subtitle,
                icon_kind,
            })?;
            Done::Now(json!({ "place": wire::recent_place(&recent) }))
        }
        Call::PinRecentPlace(call::Id { id }) => {
            let pinned = handle.pin_recent_place(id)?;
            Done::Now(json!({ "place": wire::pinned_place(&pinned) }))
        }
        Call::StorageRoots(req) => later(
            handle.storage_roots(&req.plugin_id, req.account_id),
            |roots| json!({ "roots": roots }),
        ),
        Call::StorageList(req) => later(
            handle.storage_list(
                &req.plugin_id,
                req.account_id,
                req.root,
                req.path,
                req.cursor,
            ),
            |out| json!({ "entries": out.entries, "next": out.next }),
        ),
        Call::StorageResolve(req) => later(
            handle.storage_resolve(&req.plugin_id, req.account_id, req.root, req.path),
            |out| {
                // 控制协议严禁外泄插件账号私有鉴权头（Cookie / Authorization / Token 等）
                let (safe_headers, secret_headers) =
                    solen_app::browser::split_sensitive_headers(&out.headers);
                json!({
                    "url": out.url,
                    "headers": safe_headers,
                    "hasSensitiveHeaders": !secret_headers.is_empty(),
                })
            },
        ),
        Call::GenericList(req) => later(
            handle.generic_list(
                &req.plugin_id,
                req.account_id,
                req.target,
                solen_app::plugin::GenericListQuery {
                    tab: req.tab,
                    filters: req.filters,
                    sort: req.sort,
                },
                req.cursor,
            ),
            |page| json!({ "page": wire::generic_page(&page) }),
        ),
        Call::GenericSearch(req) => later(
            handle.generic_search(
                &req.plugin_id,
                req.account_id,
                req.q,
                req.filters,
                req.cursor,
            ),
            |page| json!({ "page": wire::generic_page(&page) }),
        ),
        Call::BulkPrepare(req) => {
            let source = match req.source {
                call::BulkSourceParam::StorageFolder {
                    plugin_id,
                    account_id,
                    root,
                    path,
                } => solen_app::BulkDownloadSource::StorageFolder {
                    plugin_id,
                    account_id,
                    root,
                    path,
                },
                call::BulkSourceParam::GenericTarget {
                    plugin_id,
                    account_id,
                    target,
                    tab,
                    filters,
                    sort,
                } => solen_app::BulkDownloadSource::GenericTarget {
                    plugin_id,
                    account_id,
                    target,
                    query: solen_app::plugin::GenericListQuery { tab, filters, sort },
                },
                call::BulkSourceParam::GenericSearch {
                    plugin_id,
                    account_id,
                    q,
                    filters,
                } => solen_app::BulkDownloadSource::GenericSearch {
                    plugin_id,
                    account_id,
                    q,
                    filters,
                },
            };
            later(
                handle.prepare_bulk_download(source),
                |summary| json!({ "plan": wire::bulk_summary(&summary) }),
            )
        }
        Call::BulkConfirm(req) => {
            let folder = default_or_folder(context, req.folder)?;
            later(
                handle.confirm_bulk_download(&req.plan_id, Some(folder)),
                |res| wire::bulk_result(&res),
            )
        }
        Call::BulkCancel(req) => {
            let cancelled = handle.cancel_bulk_download(&req.plan_id);
            Done::Now(json!({ "cancelled": cancelled }))
        }
        Call::Info => Done::Now(json!({
            "protocol": PROTOCOL,
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "managedBy": solen_app::detect_managed_by().map(|managed| managed.id().to_owned()),
        })),
        Call::Quit(call::Quit { force }) => {
            let quitting = context.host.quit(force);
            Done::Later(
                async move {
                    Ok(match quitting.await {
                        Ok(Quitting::Leaving) => json!({ "quitting": true }),
                        Ok(Quitting::Busy { tasks, recording }) => json!({
                            "quitting": false,
                            "reason": "busy",
                            "tasks": tasks,
                            "recording": recording,
                        }),
                        Ok(Quitting::Unsaved(text)) => json!({
                            "quitting": false,
                            "reason": "unsaved",
                            "text": text,
                        }),
                        Ok(Quitting::Asking) => json!({ "quitting": false, "reason": "asking" }),
                        Err(_) => return Err(Fault::internal("应用没有回应退出的请求")),
                    })
                }
                .boxed(),
            )
        }
        Call::DiskAccessGuide(req) => {
            let action = match req.action {
                call::DiskAccessGuideOp::Status => crate::DiskAccessGuideAction::Status,
                call::DiskAccessGuideOp::Open => {
                    let Some(id) = req.task_id else {
                        return Err(Fault::invalid_params("action 为 open 时必须提供 taskId"));
                    };
                    crate::DiskAccessGuideAction::Open {
                        task: TaskId(id),
                        open_system_settings: req.open_system_settings.unwrap_or(true),
                    }
                }
                call::DiskAccessGuideOp::Close => crate::DiskAccessGuideAction::Close,
                call::DiskAccessGuideOp::Recheck => crate::DiskAccessGuideAction::Recheck,
                call::DiskAccessGuideOp::SwitchToLogin => {
                    crate::DiskAccessGuideAction::SwitchToLogin
                }
                call::DiskAccessGuideOp::Relaunch => crate::DiskAccessGuideAction::Relaunch,
            };
            let reply = context.host.disk_access_guide(action);
            Done::Later(
                async move {
                    match reply.await {
                        Ok(Ok(status)) => Ok(json!({
                            "supported": status.supported,
                            "open": status.open,
                            "taskId": status.task_id.map(|id| id.0),
                            "needsRelaunch": status.needs_relaunch,
                            "deniedReason": status.denied_reason,
                            "draggableAppPath": status.draggable_app_path,
                            "openedSystemSettings": status.opened_system_settings,
                            "windowNumber": status.window_number,
                        })),
                        Ok(Err(reason)) => Err(Fault::invalid_params(reason)),
                        Err(_) => Err(Fault::internal("应用没有回应引导悬浮窗请求")),
                    }
                }
                .boxed(),
            )
        }
        Call::ToolboxProbe(call::ToolboxProbeParam { path }) => {
            let join = handle.toolbox_probe(path);
            Done::Later(
                async move {
                    match join.await {
                        Ok(Ok(probe)) => Ok(json!({ "probe": probe })),
                        Ok(Err(err)) => Err(Fault::invalid_params(err.to_string())),
                        Err(_) => Err(Fault::internal("媒体探测任务异常中止")),
                    }
                }
                .boxed(),
            )
        }
        Call::ToolboxKeyframe(call::ToolboxKeyframeParam { path, start_ms }) => {
            let Some(start_us) = start_ms.checked_mul(1000) else {
                return Err(Fault::invalid_params("startMs 溢出"));
            };
            let join = handle.toolbox_probe_keyframe(
                path,
                start_us,
                solen_app::toolbox::CancelToken::new(),
            );
            Done::Later(
                async move {
                    match join.await {
                        Ok(Ok(align)) => Ok(json!({ "align": align })),
                        Ok(Err(err)) => Err(Fault::invalid_params(err.to_string())),
                        Err(_) => Err(Fault::internal("关键帧探测任务异常中止")),
                    }
                }
                .boxed(),
            )
        }
        Call::ToolboxCheck(call::ToolboxCheckParam { request }) => {
            let join = handle.toolbox_check_compatibility(request);
            Done::Later(
                async move {
                    match join.await {
                        Ok(Ok(report)) => Ok(json!({ "report": report })),
                        Ok(Err(err)) => Err(Fault::invalid_params(err.to_string())),
                        Err(_) => Err(Fault::internal("兼容性预检任务异常中止")),
                    }
                }
                .boxed(),
            )
        }
        Call::ToolboxStart(call::ToolboxStartParam { request }) => {
            let job = handle.toolbox_start(request).map_err(Fault::from)?;
            Done::Now(json!({ "job": job }))
        }
        Call::ToolboxCancel(call::ToolboxJobIdParam { id }) => {
            let cancelled = handle
                .toolbox_cancel(solen_app::ToolboxJobId(id))
                .map_err(Fault::from)?;
            Done::Now(json!({ "cancelled": cancelled }))
        }
        Call::ToolboxGet(call::ToolboxJobIdParam { id }) => {
            let job = handle.toolbox_job(solen_app::ToolboxJobId(id));
            Done::Now(json!({ "job": job }))
        }
        Call::ToolboxList => {
            let jobs = handle.toolbox_jobs();
            Done::Now(json!({ "jobs": jobs }))
        }
        Call::TranscodeStatus => {
            let join = handle.transcode_probe_env();
            let jobs = handle.transcode_list().map_err(Fault::from)?;
            Done::Later(
                async move {
                    match join.await {
                        Ok(Ok(env)) => Ok(json!({ "env": env, "jobs": jobs })),
                        Ok(Err(err)) => Err(Fault::from(err)),
                        Err(_) => Err(Fault::internal("转码环境探测异常中止")),
                    }
                }
                .boxed(),
            )
        }
        Call::TranscodeConfigure(call::TranscodeConfigureParam { config }) => {
            let saved = handle.set_transcode_config(config).map_err(Fault::from)?;
            Done::Now(json!({ "config": saved }))
        }
        Call::TranscodeProbeEnv => {
            let join = handle.transcode_probe_env();
            Done::Later(
                async move {
                    match join.await {
                        Ok(Ok(env)) => Ok(json!({ "env": env })),
                        Ok(Err(err)) => Err(Fault::from(err)),
                        Err(_) => Err(Fault::internal("转码环境探测异常中止")),
                    }
                }
                .boxed(),
            )
        }
        Call::TranscodeRollbackComponent => {
            let join = handle.transcode_rollback_component();
            Done::Later(
                async move {
                    match join.await {
                        Ok(Ok(component)) => Ok(json!({ "component": component })),
                        Ok(Err(solen_app::TranscodeError::InvalidInput(msg))) => {
                            Err(Fault::invalid_params(msg))
                        }
                        Ok(Err(err)) => Err(Fault::internal(err.to_string())),
                        Err(_) => Err(Fault::internal("转码组件回退异常中止")),
                    }
                }
                .boxed(),
            )
        }
        Call::TranscodeUninstallComponent => {
            let join = handle.transcode_uninstall_component();
            Done::Later(
                async move {
                    match join.await {
                        Ok(Ok(())) => Ok(json!({ "uninstalled": true })),
                        Ok(Err(solen_app::TranscodeError::InvalidInput(msg))) => {
                            Err(Fault::invalid_params(msg))
                        }
                        Ok(Err(err)) => Err(Fault::internal(err.to_string())),
                        Err(_) => Err(Fault::internal("转码组件卸载异常中止")),
                    }
                }
                .boxed(),
            )
        }
        Call::TranscodeEnqueue(call::TranscodeEnqueueParam { request }) => {
            let job = handle.transcode_enqueue(request).map_err(Fault::from)?;
            Done::Now(json!({ "job": job }))
        }
        Call::TranscodeRetry(call::Id { id }) => {
            let job = handle
                .transcode_retry(solen_app::TranscodeJobId(id))
                .map_err(Fault::from)?;
            Done::Now(json!({ "job": job }))
        }
        Call::TranscodeCancel(call::Id { id }) => {
            let cancelled = handle
                .transcode_cancel(solen_app::TranscodeJobId(id))
                .map_err(Fault::from)?;
            Done::Now(json!({ "cancelled": cancelled }))
        }
        Call::TranscodeRemove(call::Id { id }) => {
            let removed = handle
                .transcode_remove(solen_app::TranscodeJobId(id))
                .map_err(Fault::from)?;
            Done::Now(json!({ "removed": removed }))
        }
        Call::TranscodeGet(call::Id { id }) => {
            let job = handle
                .transcode_get(solen_app::TranscodeJobId(id))
                .map_err(Fault::from)?;
            Done::Now(json!({ "job": job }))
        }
        Call::TranscodeList => {
            let jobs = handle.transcode_list().map_err(Fault::from)?;
            Done::Now(json!({ "jobs": jobs }))
        }
        Call::TranscodeClearFinished => {
            let cleared = handle.transcode_clear_finished().map_err(Fault::from)?;
            Done::Now(json!({ "cleared": cleared }))
        }
        Call::LiveReservationCreate(call::LiveReservationCreateParam { request }) => {
            let reservation = handle
                .live_reservation_create(request)
                .map_err(Fault::from)?;
            Done::Now(json!({ "reservation": reservation }))
        }
        Call::LiveReservationProbeNow(call::Id { id }) => {
            let reservation = handle
                .live_reservation_probe_now(solen_app::LiveReservationId(id))
                .map_err(Fault::from)?;
            Done::Now(json!({ "reservation": reservation }))
        }
        Call::LiveReservationCancel(call::Id { id }) => {
            let reservation = handle
                .live_reservation_cancel(solen_app::LiveReservationId(id))
                .map_err(Fault::from)?;
            Done::Now(json!({ "reservation": reservation }))
        }
        Call::LiveReservationRemove(call::Id { id }) => {
            let removed = handle
                .live_reservation_remove(solen_app::LiveReservationId(id))
                .map_err(Fault::from)?;
            Done::Now(json!({ "removed": removed }))
        }
        Call::LiveReservationGet(call::Id { id }) => {
            let reservation = handle
                .live_reservation_get(solen_app::LiveReservationId(id))
                .map_err(Fault::from)?;
            Done::Now(json!({ "reservation": reservation }))
        }
        Call::LiveReservationList => {
            let reservations = handle.live_reservation_list().map_err(Fault::from)?;
            Done::Now(json!({ "reservations": reservations }))
        }
        Call::PostprocessPresets => {
            let report = handle.postprocess_catalog().map_err(Fault::from)?;
            Done::Now(json!({
                "presets": report.presets,
                "catalog": report.catalog,
            }))
        }
        Call::PostprocessSavePreset(call::PostprocessSavePresetParam { preset }) => {
            let saved = handle
                .postprocess_save_preset(preset)
                .map_err(Fault::from)?;
            Done::Now(json!({ "preset": saved }))
        }
        Call::PostprocessDeletePreset(call::PostprocessPresetIdParam { id }) => {
            let deleted = handle.postprocess_delete_preset(&id).map_err(Fault::from)?;
            Done::Now(json!({ "deleted": deleted }))
        }
        Call::PostprocessEnqueue(req) => {
            let job = handle
                .postprocess_enqueue(solen_app::NewPipelineJobRequest {
                    source_task_id: req.task_id.map(TaskId),
                    source_path: req.source_path,
                    preset_id: req.preset_id,
                    preset_name: req.preset_name,
                    steps: req.steps,
                    output_dir: req.output_dir,
                    conflict: req.conflict,
                })
                .map_err(Fault::from)?;
            Done::Now(json!({ "job": job }))
        }
        Call::PostprocessCancel(call::Id { id }) => {
            let cancelled = handle
                .postprocess_cancel(solen_app::PipelineJobId(id))
                .map_err(Fault::from)?;
            Done::Now(json!({ "cancelled": cancelled }))
        }
        Call::PostprocessRetry(call::Id { id }) => {
            let job = handle
                .postprocess_retry(solen_app::PipelineJobId(id))
                .map_err(Fault::from)?;
            Done::Now(json!({ "job": job }))
        }
        Call::PostprocessRemove(call::Id { id }) => {
            let removed = handle
                .postprocess_remove(solen_app::PipelineJobId(id))
                .map_err(Fault::from)?;
            Done::Now(json!({ "removed": removed }))
        }
        Call::PostprocessGet(call::Id { id }) => {
            let job = handle
                .postprocess_get(solen_app::PipelineJobId(id))
                .map_err(Fault::from)?;
            Done::Now(json!({ "job": job }))
        }
        Call::PostprocessList => {
            let jobs = handle.postprocess_list().map_err(Fault::from)?;
            Done::Now(json!({ "jobs": jobs }))
        }
        Call::PostprocessClearFinished => {
            let cleared = handle.postprocess_clear_finished().map_err(Fault::from)?;
            Done::Now(json!({ "cleared": cleared }))
        }
        Call::Navigate(req) => {
            let resize = match (req.width, req.height) {
                (Some(w), Some(h)) => {
                    if !w.is_finite() || !h.is_finite() || w < 360. || h < 360. {
                        return Err(Fault::invalid_params(
                            "width 与 height 须为不小于 360 的有限数值",
                        ));
                    }
                    Some((w, h))
                }
                (None, None) => None,
                _ => return Err(Fault::invalid_params("width 与 height 须同时提供")),
            };
            let reply = context.host.navigate_window(crate::WindowNavigateAction {
                section: req.section,
                video_instances_modal: req.video_instances_modal,
                video_instances_tab: req.video_instances_tab,
                video_work_tab: req.video_work_tab,
                video_source: req.video_source,
                video_category: req.video_category,
                video_search: req.video_search,
                video_batch_mode: req.video_batch_mode,
                video_show_adult: req.video_show_adult,
                video_source_dropdown: req.video_source_dropdown,
                video_flat_categories: req.video_flat_categories,
                video_scroll_y: req.video_scroll_y,
                locale: req.locale,
                plugin_id: req.plugin_id,
                account_id: req.account_id,
                cmdk_open: req.cmdk_open,
                cmdk_query: req.cmdk_query,
                plugins_open: req.plugins_open,
                places_category: req.places_category,
                toolbox_open: req.toolbox_open,
                toolbox_path: req.toolbox_path,
                task_id: req.task_id.map(solen_app::TaskId),
                live_reservation_id: req.live_reservation_id.map(solen_app::LiveReservationId),
                home: req.home,
                popover: req.popover,
                clip_open: req.clip_open,
                clip_start: req.clip_start,
                clip_end: req.clip_end,
                append_subtitles_open: req.append_subtitles_open,
                resize,
            });
            Done::Later(
                async move {
                    match reply.await {
                        Ok(Ok(st)) => Ok(json!({
                            "supported": st.supported,
                            "section": st.section,
                            "cmdkOpen": st.cmdk_open,
                            "overlay": st.overlay,
                        })),
                        Ok(Err(reason)) => Err(Fault::invalid_params(reason)),
                        Err(_) => Err(Fault::internal("应用没有回应窗口导航请求")),
                    }
                }
                .boxed(),
            )
        }
    })
}

fn unix_seconds() -> Result<i64, Fault> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_secs()).ok())
        .ok_or_else(|| Fault::internal("系统时间不对"))
}

fn default_or_folder(context: &Context, folder: Option<PathBuf>) -> Result<PathBuf, Fault> {
    Ok(match folder {
        Some(folder) => folder,
        None => context
            .handle
            .settings()?
            .folder
            .unwrap_or_else(|| context.folder.clone()),
    })
}

fn format_pasted_lines(lines: Vec<Result<solen_app::Task, solen_app::Rejected>>) -> Vec<Value> {
    lines
        .into_iter()
        .map(|line| match line {
            Ok(task) => json!({ "id": task.id.0 }),
            Err(rejected) => json!({
                "text": rejected.text,
                "error": rpc::error(&Fault::from(*rejected.reason)),
            }),
        })
        .collect()
}

fn format_submit_outcome(outcome: SubmitOutcome) -> Value {
    match outcome {
        SubmitOutcome::Single(lines) => json!({
            "kind": "single",
            "lines": format_pasted_lines(lines),
        }),
        SubmitOutcome::Batch(batch) => json!({
            "kind": "batch",
            "batch": wire::batch(&batch),
        }),
    }
}

fn parse_proxy(value: &str) -> Result<Proxy, Fault> {
    match value {
        "system" => Ok(Proxy::System),
        "direct" => Ok(Proxy::Direct),
        address => Url::parse(address)
            .map(Proxy::Url)
            .map_err(|_| Fault::invalid_params("invalid proxy URL")),
    }
}

fn task_proxy(value: &str) -> Result<Option<Proxy>, Fault> {
    if value == "inherit" {
        Ok(None)
    } else {
        parse_proxy(value).map(Some)
    }
}

fn parse_postprocess_binding(
    preset: Option<String>,
    steps: Option<Vec<solen_app::PipelineStep>>,
) -> Result<Option<solen_app::TaskPostprocessBinding>, Fault> {
    if preset.is_some() && steps.is_some() {
        return Err(Fault::invalid_params(
            "postprocess_preset 与 postprocess 步骤数组不能同时指定",
        ));
    }
    if let Some(steps) = steps {
        let binding = solen_app::TaskPostprocessBinding::Steps { steps };
        binding.validate().map_err(Fault::from)?;
        return Ok(Some(binding));
    }
    let Some(raw) = preset else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "auto" {
        return Ok(Some(solen_app::TaskPostprocessBinding::Auto));
    }
    if trimmed == "none" {
        return Ok(Some(solen_app::TaskPostprocessBinding::None));
    }
    let binding = solen_app::TaskPostprocessBinding::Preset {
        preset_id: trimmed.to_owned(),
    };
    binding.validate().map_err(Fault::from)?;
    Ok(Some(binding))
}

fn paste(
    context: &Context,
    text: &str,
    folder: Option<PathBuf>,
    proxy: Option<&str>,
    postprocess: Option<solen_app::TaskPostprocessBinding>,
) -> Result<Done, Fault> {
    let auto_categorize = folder.is_none();
    let folder = default_or_folder(context, folder)?;
    let at = unix_seconds()?;
    let pasting = context.handle.paste_with_postprocess(
        text,
        &folder,
        at,
        auto_categorize,
        solen_app::TaskProxy(task_proxy(proxy.unwrap_or("inherit"))?),
        postprocess,
    );
    Ok(later(
        async move { pasting.await.map(Ok::<_, Error>) },
        |lines| json!({ "lines": format_pasted_lines(lines) }),
    ))
}

fn add_single_task(
    context: &Context,
    raw_url: &str,
    headers: Vec<(String, String)>,
    folder: Option<PathBuf>,
    proxy: Option<&str>,
    filename: Option<String>,
    postprocess: Option<solen_app::TaskPostprocessBinding>,
) -> Result<Done, Fault> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(Fault::invalid_params("url 不能为空"));
    }
    let folder = default_or_folder(context, folder)?;
    let mut parsed = solen_app::intake::split(trimmed, &folder)
        .map_err(|e| Fault::invalid_params(e.to_string()))?;
    if parsed.len() != 1 {
        return Err(Fault::invalid_params(
            "tasks.add 仅接受单条链接，多条链接请使用 tasks.paste",
        ));
    }
    let mut intake = parsed
        .remove(0)
        .map_err(|r| Fault::invalid_params(r.reason.to_string()))?;
    intake.headers.extend(headers);
    let at = unix_seconds()?;
    let lang = effective_language(&context.handle);
    let options = solen_app::AddOptions {
        suggested_filename: filename,
        proxy: solen_app::TaskProxy(task_proxy(proxy.unwrap_or("inherit"))?),
        speed_limit: None,
        start_paused: false,
        postprocess,
    };
    let adding = context.handle.add_with_options(intake, options, at);
    Ok(later(
        adding,
        move |task| json!({ "task": wire::task(&task, lang) }),
    ))
}

fn batch_paste(
    context: &Context,
    text: &str,
    title: Option<String>,
    folder: Option<PathBuf>,
    preview_mixed: bool,
) -> Result<Done, Fault> {
    let auto_categorize = folder.is_none();
    let folder = default_or_folder(context, folder)?;
    let at = unix_seconds()?;
    let job = if preview_mixed {
        context
            .handle
            .preview_text(text, title, &folder, auto_categorize, at)
    } else {
        context.handle.submit_text(
            text,
            title,
            BatchSource::Paste,
            &folder,
            auto_categorize,
            at,
        )
    };
    Ok(later(job, format_submit_outcome))
}

fn batch_import_paths(
    context: &Context,
    paths: Vec<PathBuf>,
    title: Option<String>,
    folder: Option<PathBuf>,
    preview_mixed: bool,
) -> Result<Done, Fault> {
    let auto_categorize = folder.is_none();
    let folder = default_or_folder(context, folder)?;
    let at = unix_seconds()?;
    let job = if preview_mixed {
        context
            .handle
            .preview_paths(paths, title, folder, auto_categorize, at)
    } else {
        context
            .handle
            .submit_paths(paths, title, folder, auto_categorize, at)
    };
    Ok(later(job, format_submit_outcome))
}

fn set_batch_preferences(
    handle: &Handle,
    patch: call::SetBatchPreferences,
) -> Result<solen_app::Batch, Fault> {
    let batch_id = BatchId(patch.id);
    Ok(handle.update_batch_preferences(batch_id, |prefs| {
        if let Some(max_height) = patch.max_height {
            prefs.max_height = max_height;
        }
        if let Some(pref) = patch.web_preference {
            prefs.web_preference = match pref {
                call::Preference::Compatible => Preference::Compatible,
                call::Preference::Quality => Preference::Quality,
            };
        }
        if let Some(audio_only) = patch.audio_only {
            prefs.audio_only = audio_only;
        }
        if let Some(folder) = patch.folder {
            prefs.folder = folder;
        }
        if let Some(auto_categorize) = patch.auto_categorize {
            prefs.auto_categorize = auto_categorize;
        }
        if let Some(naming_template) = patch.naming_template {
            prefs.naming_template = naming_template;
        }
    })?)
}

fn set_batch_item_override(
    handle: &Handle,
    patch: call::SetBatchItemOverride,
) -> Result<solen_app::Batch, Fault> {
    let batch_id = BatchId(patch.id);
    let item_id = BatchItemId(patch.item_id);
    Ok(handle.update_batch_item_override(batch_id, item_id, |ov| {
        if let Some(mh) = patch.max_height {
            ov.max_height = match mh {
                call::ItemMaxHeightPatch::Inherit => None,
                call::ItemMaxHeightPatch::Unlimited => Some(None),
                call::ItemMaxHeightPatch::Cap(h) => Some(Some(h)),
            };
        }
        if let Some(audio_only) = patch.audio_only {
            ov.audio_only = audio_only;
        }
        if let Some(custom_name) = patch.custom_name {
            ov.custom_name = custom_name;
        }
        if let Some(subfolder) = patch.subfolder {
            ov.subfolder = subfolder;
        }
    })?)
}

fn parse_failure_kind(code: &str) -> Result<FailureKind, Fault> {
    FailureKind::parse(code)
        .ok_or_else(|| Fault::invalid_params(format!("unknown failureKind: {code}")))
}

fn batch_act(handle: &Handle, act: call::BatchAct) -> Result<Done, Fault> {
    let id = BatchId(act.id);
    Ok(match act.action {
        call::BatchAction::Pause => {
            let count = handle.pause_batch(id)?;
            Done::Now(json!({ "count": count }))
        }
        call::BatchAction::Resume => {
            let count = handle.resume_batch(id)?;
            Done::Now(json!({ "count": count }))
        }
        call::BatchAction::MoveToFront => {
            let count = handle.move_batch_to_front(id)?;
            Done::Now(json!({ "count": count }))
        }
        call::BatchAction::RetryFailed => {
            let only = match act.failure_kind.as_deref() {
                Some(code) => Some(parse_failure_kind(code)?),
                None => None,
            };
            let count = handle.retry_batch_failed(id, only)?;
            Done::Now(json!({ "count": count }))
        }
        call::BatchAction::InstallPlugin => {
            let count = handle.reinstall_batch_failed_plugins(id)?;
            Done::Now(json!({ "count": count }))
        }
        call::BatchAction::ApplyCurl => {
            let curl_text = act
                .curl
                .as_deref()
                .ok_or_else(|| Fault::invalid_params("apply-curl requires curl parameter"))?;
            let count = handle.apply_curl_to_batch_failed(id, curl_text)?;
            Done::Now(json!({ "count": count }))
        }
        call::BatchAction::DiscardFailedGroup => {
            let code = act.failure_kind.as_deref().ok_or_else(|| {
                Fault::invalid_params("discard-failed-group requires failureKind parameter")
            })?;
            let kind = parse_failure_kind(code)?;
            later(
                handle.discard_batch_failed_group(id, kind),
                |count| json!({ "count": count }),
            )
        }
        call::BatchAction::Discard => later(handle.discard_batch(id), |leftovers| {
            let leftovers: Vec<String> = leftovers.iter().map(ToString::to_string).collect();
            json!({ "leftovers": leftovers })
        }),
    })
}

fn act(handle: &Handle, id: TaskId, action: call::Action) -> Result<Done, Fault> {
    // 暂停、停止与放弃不报没有这个任务
    handle.task(id)?;
    match action {
        call::Action::Pause => handle.pause(id),
        call::Action::Stop => handle.stop(id),
        call::Action::Resume => drop(handle.resume(id)?),
        call::Action::InstallPlugin => drop(handle.install_task_plugin(id)?),
        call::Action::Seed => handle.seed(id)?,
        call::Action::StopSeeding => handle.stop_seeding(id)?,
        call::Action::WriteRecorded => drop(handle.write_recorded(id)?),
        call::Action::SwitchToHls => drop(handle.switch_to_hls(id)?),
        call::Action::SwitchToMatroska => drop(handle.switch_to_matroska(id)?),
        call::Action::Offload => drop(handle.offload(id, CloudProvider::PikPak)?),
        call::Action::OpenPage => handle.open_page(id)?,
        call::Action::RequestExtensionCookies => {
            let query = handle.request_extension_cookies(id)?;
            return Ok(Done::Now(json!({
                "requestId": query.request_id,
                "site": query.site,
            })));
        }
        call::Action::StartNow => drop(handle.start_now(id)?),
        call::Action::MoveToFront => handle.move_to_front(&[id])?,
        call::Action::Reannounce => handle.reannounce_torrent(id)?,
        call::Action::Forget => return Ok(later(handle.forget(id), |()| json!({}))),
        call::Action::DeleteFiles => {
            return Ok(later(handle.delete_with_files(id), |()| json!({})));
        }
        call::Action::Discard => {
            return Ok(later(handle.discard(id), |leftovers| {
                let leftovers: Vec<String> = leftovers.iter().map(ToString::to_string).collect();
                json!({ "leftovers": leftovers })
            }));
        }
    }
    Ok(Done::Now(json!({})))
}

/// 协议里的选择对应的服务的：变体与音轨由可选项里的下标换成身份，没给保存目录的按建任务时目录与分目录设置解析。
fn chosen(handle: &Handle, id: TaskId, answer: call::Answer) -> Result<Answer, Fault> {
    let place = |folder: Option<PathBuf>,
                 category: Option<solen_app::Category>|
     -> Result<PathBuf, Fault> {
        Ok(match folder {
            Some(folder) => folder,
            None => {
                let task = handle.task(id)?;
                let pending = task
                    .spec
                    .pending()
                    .ok_or_else(|| Fault::invalid_params(format!("{id}没有在等选择")))?;
                if pending.auto_categorize
                    && let Some(cat) = category
                {
                    let settings = handle.settings()?;
                    settings.resolve_folder(&pending.folder, true, cat)
                } else {
                    pending.folder.clone()
                }
            }
        })
    };
    Ok(match answer {
        call::Answer::Hls {
            variant,
            audio,
            audios,
            subtitle,
            subtitles,
            subtitle_delivery,
            output,
            audio_only,
            clip_start_ms,
            clip_end_ms,
            live_start,
            live_from_end_secs,
            live_max_duration_secs,
            folder,
            ..
        } => {
            if audio.is_some() && audios.is_some() {
                return Err(Fault::invalid_params("audio 与 audios 不能同时指定"));
            }
            if subtitle.is_some() && subtitles.is_some() {
                return Err(Fault::invalid_params("subtitle 与 subtitles 不能同时指定"));
            }
            let clip = match (clip_start_ms, clip_end_ms) {
                (None, None) => None,
                (Some(start), end) => {
                    Some(solen_app::ClipRange::from_millis(start, end).map_err(Fault::from)?)
                }
                (None, Some(end)) => {
                    Some(solen_app::ClipRange::from_millis(0, Some(end)).map_err(Fault::from)?)
                }
            };
            let start = match (live_start, live_from_end_secs) {
                (None, None) | (Some(call::LiveStartParam::LiveEdge), None) => {
                    solen_app::LiveStartMode::LiveEdge
                }
                (Some(call::LiveStartParam::WindowStart), None) => {
                    solen_app::LiveStartMode::WindowStart
                }
                (Some(call::LiveStartParam::FromEnd), Some(secs)) if secs > 0 => {
                    solen_app::LiveStartMode::FromEnd { secs }
                }
                (None, Some(secs)) if secs > 0 => solen_app::LiveStartMode::FromEnd { secs },
                (Some(call::LiveStartParam::FromEnd), _) => {
                    return Err(Fault::invalid_params(
                        "liveStart 为 from-end 时必须指定大于 0 的 liveFromEndSecs",
                    ));
                }
                (_, Some(_)) => {
                    return Err(Fault::invalid_params(
                        "liveFromEndSecs 仅可与 liveStart = from-end 同用且须大于 0",
                    ));
                }
            };
            let live_options = solen_app::LiveRecordOptions {
                start,
                max_duration_secs: live_max_duration_secs,
            };
            live_options.validate().map_err(Fault::from)?;
            let audio_list = audios.or_else(|| audio.map(|idx| vec![idx]));
            let sub_list = subtitles.or_else(|| subtitle.map(|idx| vec![idx]));
            Answer::Hls {
                preference: tracks_multi(
                    handle,
                    id,
                    variant,
                    audio_list.as_deref(),
                    sub_list.as_deref(),
                )?,
                output: output.into(),
                subtitles: subtitle_delivery.into(),
                audio_only,
                clip,
                live_options,
                folder: place(
                    folder,
                    Some(if audio_only {
                        solen_app::Category::Audio
                    } else {
                        solen_app::Category::Video
                    }),
                )?,
            }
        }
        call::Answer::FlvLive {
            container,
            max_duration_secs,
            folder,
            ..
        } => {
            if max_duration_secs == Some(0) {
                return Err(Fault::invalid_params("maxDurationSecs 必须大于 0"));
            }
            Answer::FlvLive {
                container: container.into(),
                max_duration_secs,
                folder: place(folder, Some(solen_app::Category::Video))?,
            }
        }
        call::Answer::Web {
            choice,
            container,
            subtitles,
            subtitle_delivery,
            folder,
            ..
        } => {
            let cat = match handle.stage(id)? {
                Some(Stage::Asking(Offer::WebQuality(resolved))) => {
                    let settings = handle.settings()?;
                    resolved
                        .choices
                        .get(choice)
                        .map(|option| settings.categories.classify_web(option))
                }
                _ => None,
            };
            Answer::Web {
                choice,
                container: container.map(Into::into),
                subtitles,
                subtitle_delivery: subtitle_delivery.map(Into::into).unwrap_or_default(),
                folder: place(folder, cat)?,
            }
        }
        call::Answer::Paired {
            container, folder, ..
        } => Answer::Paired {
            container: container.into(),
            folder: place(folder, Some(solen_app::Category::Video))?,
        },
        call::Answer::Files { wanted, folder, .. } => Answer::Files {
            wanted,
            folder: place(folder, Some(solen_app::Category::Torrent))?,
        },
        call::Answer::File { folder, .. } => {
            let name = handle.task(id)?.spec.title;
            let cat = Some(handle.settings()?.categories.classify_file(&name));
            Answer::File {
                folder: place(folder, cat)?,
            }
        }
        call::Answer::Tracks { index, audio } => Answer::Tracks {
            index,
            audio,
            folder: None,
            name: None,
        },
        call::Answer::Stream { index } => Answer::Stream(index),
        call::Answer::OpenPage {} => Answer::OpenPage,
        call::Answer::FindPlugin {} => Answer::FindPlugin,
        call::Answer::BackToStreams {} => Answer::BackToStreams,
        call::Answer::Found {} => Answer::Found,
        call::Answer::Install {} => Answer::Install,
        call::Answer::SkipInstall {} => Answer::SkipInstall,
        call::Answer::LoggedIn {} => Answer::LoggedIn,
        call::Answer::SkipLogin {} => Answer::SkipLogin,
        call::Answer::Duplicate { mode, name } => Answer::Duplicate(match mode {
            call::DuplicateMode::AutoNumber => solen_app::DuplicateChoice::AutoNumber,
            call::DuplicateMode::Overwrite => solen_app::DuplicateChoice::Overwrite,
            call::DuplicateMode::Rename => {
                let name = name.ok_or_else(|| {
                    Fault::invalid_params("duplicate rename requires a non-empty name")
                })?;
                solen_app::DuplicateChoice::Rename(name)
            }
        }),
    })
}

fn tracks_multi(
    handle: &Handle,
    id: TaskId,
    variant: Option<usize>,
    audios: Option<&[usize]>,
    subtitles: Option<&[usize]>,
) -> Result<Tracks, Fault> {
    let probe: Box<Probe> = match handle.stage(id)? {
        Some(Stage::Asking(Offer::Quality(probe) | Offer::Confirm(Recognized::Hls(probe)))) => {
            probe
        }
        _ if variant.is_none() && audios.is_none() && subtitles.is_none() => {
            return Ok(Tracks::default());
        }
        _ => return Err(Fault::invalid_params(format!("{id}没有在等选画质"))),
    };
    solen_app::track_preference_multi(&probe, variant, audios, subtitles)
        .map_err(Fault::invalid_params)
}

/// 当前有效界面语言（用于诊断与网络检测结果本地化）。
fn effective_language(handle: &Handle) -> solen_app::Language {
    handle
        .settings()
        .ok()
        .and_then(|s| s.language)
        .unwrap_or_else(solen_app::Language::system)
}

/// 要改的设置；有一项不对时都不改。
fn configure(handle: &Handle, patch: call::Patch) -> Result<(), Fault> {
    let url = |text: &str| {
        Url::parse(text).map_err(|error| Fault::invalid_params(format!("{text}：{error}")))
    };
    let call::Patch {
        folder,
        proxy,
        theme,
        language,
        seeding,
        upload_limit,
        torrent_proxy,
        torrent_port,
        dht_bootstrap_nodes,
        check_updates,
        update_mode,
        web_preference,
        max_height,
        confirm_before_start,
        web_pages,
        max_concurrent,
        download_limit,
        categorize,
        categories,
        on_duplicate,
        checksum,
        clipboard_monitor,
        system_notifications,
        browser,
        schedule,
        aria2_enabled,
        aria2_port,
        mcp_enabled,
        mcp_port,
        mcp_allow_query,
        mcp_allow_search,
        mcp_allow_create,
        mcp_allow_lan,
        stream_player,
        required_audio_languages,
        required_subtitle_languages,
    } = patch;
    let proxy = proxy.as_deref().map(parse_proxy).transpose()?;
    let torrent_proxy = match torrent_proxy {
        None => None,
        Some(address) => Some(address.as_deref().map(url).transpose()?),
    };
    let language = match language.as_deref() {
        None => None,
        Some("system") => Some(Setting::Language(None)),
        Some(tag) => Some(Setting::Language(Some(
            solen_app::Language::from_tag(tag).ok_or_else(|| {
                Fault::invalid_params("language must be system, zh-Hans, zh-Hant or en")
                    .with_parameters(json!({"field":"language"}))
            })?,
        ))),
    };
    let theme = theme.map(|theme| match theme {
        call::Theme::Eclipse => Theme::Eclipse,
        call::Theme::BloodMoon => Theme::BloodMoon,
    });
    let seeding = seeding.map(|seeding| match seeding {
        call::Seeding::Off {} => Seeding::Off,
        call::Seeding::Until {
            ratio_percent,
            minutes,
        } => Seeding::Until {
            ratio_percent,
            minutes,
        },
    });
    let preference = web_preference.map(|preference| match preference {
        call::Preference::Compatible => Preference::Compatible,
        call::Preference::Quality => Preference::Quality,
    });
    let categories = match categories {
        None => None,
        Some(patch_map) => {
            let mut rules = handle.settings()?.categories;
            for (key, item) in patch_map {
                let cat = solen_app::Category::parse(&key).ok_or_else(|| {
                    Fault::invalid_params(format!("unknown category: {key}"))
                        .with_parameters(json!({"field":"categories"}))
                })?;
                let mut current = rules.get(cat).clone();
                if let Some(exts) = item.extensions {
                    current.extensions = exts;
                }
                if let Some(folder) = item.folder {
                    current.folder = folder;
                }
                rules.set(cat, current);
            }
            Some(rules)
        }
    };
    let on_duplicate = on_duplicate.map(|policy| match policy {
        call::DuplicatePolicy::AutoNumber => solen_app::DuplicatePolicy::AutoNumber,
        call::DuplicatePolicy::Ask => solen_app::DuplicatePolicy::Ask,
    });
    let checksum = checksum.map(|mode| match mode {
        call::ChecksumMode::Sha256 => solen_app::ChecksumMode::Sha256,
        call::ChecksumMode::Sha256AndMd5 => solen_app::ChecksumMode::Sha256AndMd5,
        call::ChecksumMode::Off => solen_app::ChecksumMode::Off,
    });
    let browser = match browser {
        None => None,
        Some(patch) => {
            let mut current = handle.settings()?.browser;
            if let Some(auto_takeover) = patch.auto_takeover {
                current.auto_takeover = auto_takeover;
            }
            if let Some(min_size_bytes) = patch.min_size_bytes {
                current.min_size_bytes = min_size_bytes;
            }
            if let Some(extensions) = patch.extensions {
                current.extensions = extensions;
            }
            if let Some(excluded_sites) = patch.excluded_sites {
                current.excluded_sites = excluded_sites;
            }
            Some(current)
        }
    };
    let update_mode = update_mode.map(|mode| match mode {
        call::UpdateMode::AutoPrepare => solen_app::UpdateMode::AutoPrepare,
        call::UpdateMode::NotifyOnly => solen_app::UpdateMode::NotifyOnly,
        call::UpdateMode::Manual => solen_app::UpdateMode::Manual,
    });
    if let (Some(check), Some(mode)) = (check_updates, update_mode)
        && check != mode.checks_automatically()
    {
        return Err(
            Fault::invalid_params("checkUpdates conflicts with updateMode")
                .with_parameters(json!({"field": "updateMode"})),
        );
    }
    let stream_player = stream_player.map(|mode| match mode {
        call::StreamPlayerMode::BuiltIn => solen_app::StreamPlayerMode::BuiltIn,
        call::StreamPlayerMode::External => solen_app::StreamPlayerMode::External,
    });
    let changes = [
        folder.map(Setting::Folder),
        proxy.map(Setting::Proxy),
        theme.map(Setting::Theme),
        language,
        seeding.map(Setting::Seeding),
        upload_limit.map(Setting::UploadLimit),
        torrent_proxy.map(Setting::TorrentProxy),
        torrent_port.map(Setting::TorrentPort),
        dht_bootstrap_nodes.map(Setting::DhtBootstrapNodes),
        check_updates.map(Setting::CheckUpdates),
        update_mode.map(Setting::UpdateMode),
        preference.map(Setting::WebPreference),
        max_height.map(Setting::MaxHeight),
        confirm_before_start.map(Setting::ConfirmBeforeStart),
        web_pages.map(Setting::WebPages),
        max_concurrent.map(Setting::MaxConcurrent),
        download_limit.map(Setting::DownloadLimit),
        categorize.map(Setting::Categorize),
        categories.map(Setting::Categories),
        on_duplicate.map(Setting::OnDuplicate),
        checksum.map(Setting::Checksum),
        clipboard_monitor.map(Setting::ClipboardMonitor),
        system_notifications.map(Setting::SystemNotifications),
        browser.map(Setting::Browser),
        schedule.map(Setting::Schedule),
        aria2_enabled.map(Setting::Aria2Enabled),
        aria2_port.map(Setting::Aria2Port),
        mcp_enabled.map(Setting::McpEnabled),
        mcp_port.map(Setting::McpPort),
        mcp_allow_query.map(Setting::McpAllowQuery),
        mcp_allow_search.map(Setting::McpAllowSearch),
        mcp_allow_create.map(Setting::McpAllowCreate),
        mcp_allow_lan.map(Setting::McpAllowLan),
        stream_player.map(Setting::StreamPlayer),
        required_audio_languages.map(Setting::RequiredAudioLanguages),
        required_subtitle_languages.map(Setting::RequiredSubtitleLanguages),
    ];
    Ok(handle.configure(changes.into_iter().flatten().collect())?)
}
