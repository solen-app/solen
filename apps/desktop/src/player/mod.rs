//! 内置全格式无边框边下边播播放器管理器与主舞台状态联动。
//!
//! 生命周期完全独立于主窗口左栏的选中任务：用户切换查看其他下载任务时播放窗绝不中断；
//! 任务被放弃/删除、BT 对应文件被取消勾选或 Solen 退出时，先经私有 IPC 优雅退出播放窗并兜底回收子进程。

pub mod ipc;
pub mod locate;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::{Context, Task as GpuiTask};
use serde_json::json;
use solen_app::{Language, StreamPlayerMode, TaskId, Theme};
use tokio::sync::mpsc;

use self::ipc::{
    IpcSession, MpvEvent, RawCommand, SessionFiles, StartupFailure, StderrTail, encode_command,
    encode_observe, is_abnormal_exit, poll_child_exit, startup_failure_from_status,
};
use self::locate::{ExternalPlayer, detect_external_player, launch_external, locate_builtin};

/// 嵌入编译器的 Solen 双主题无边框播放器皮肤脚本。
const SOLEN_OSC_LUA: &str = include_str!("solen_osc.lua");

/// 优雅关闭播放窗等待子进程退出的最长时间，超时后强制终止。
const GRACEFUL_QUIT_TIMEOUT: Duration = Duration::from_millis(450);

/// 发起一次边下边播或媒体播放请求所需的上下文参数。
pub struct PlayRequest {
    pub task_id: TaskId,
    pub file_index: Option<i32>,
    pub title: String,
    pub stream_url: String,
    pub mode: StreamPlayerMode,
    /// 若用户从分体下拉菜单显式选择了某个外部播放器，则优先使用该播放器而不改动全局偏好。
    pub override_external: Option<ExternalPlayer>,
    /// 当前流是否为下载中的动态 HLS 播放列表（任务完成后需无缝接力到成品 Range 流）。
    pub is_dynamic_hls: bool,
    /// 当前播放源是否依赖 `StreamServer` 访问令牌（本地文件路径直播时为 `false`）。
    pub uses_stream_token: bool,
    pub theme: Theme,
    pub language: Language,
}

/// 供 Solen 右侧主舞台实时渲染的只读播放状态快照。
#[derive(Debug, Clone, PartialEq)]
pub struct PlayerSnapshot {
    pub task_id: TaskId,
    pub file_index: Option<i32>,
    pub title: String,
    pub is_dynamic_hls: bool,
    pub uses_stream_token: bool,
    pub paused: bool,
    pub buffering: bool,
    pub ontop: bool,
    pub position_secs: Option<f64>,
    pub duration_secs: Option<f64>,
    pub speed: f64,
}

/// 单个正在运行的内置播放子进程会话。
struct ActiveSession {
    generation: u64,
    snapshot: PlayerSnapshot,
    child: Arc<Mutex<Child>>,
    cached_exit: Arc<Mutex<Option<ExitStatus>>>,
    stderr: Arc<StderrTail>,
    ipc_connected: Arc<AtomicBool>,
    host_stopping: Arc<AtomicBool>,
    files: SessionFiles,
    cmd_tx: mpsc::UnboundedSender<RawCommand>,
    ipc_thread: Option<std::thread::JoinHandle<()>>,
    _event_pump: GpuiTask<()>,
}

/// 内置播放器最近一次启动失败的上下文记录（供主舞台与通知条渲染三语诊断及系统播放器回退）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerStartupFailure {
    pub seq: u64,
    pub task_id: TaskId,
    pub failure: StartupFailure,
    /// 启动失败发生时探测缓存的首个可用外部播放器（避免 `render` 热路径每帧同步遍历 `PATH`）
    pub fallback_external: Option<ExternalPlayer>,
}

/// 将内置播放器启动失败或播放期间异常退出格式化为面向用户的三语说明（保留退出码/信号与截断后的干净 stderr）。
pub fn format_startup_failure(failure: &StartupFailure, language: Language) -> String {
    let reason = if let Some(sig) = failure.signal {
        match language {
            Language::Hans => format!("内置播放器意外中止（信号 {sig}）"),
            Language::Hant => format!("內建播放器意外中止（訊號 {sig}）"),
            Language::English => format!("Built-in player terminated unexpectedly (signal {sig})"),
        }
    } else if let Some(code) = failure.exit_code {
        if failure.after_connect {
            match language {
                Language::Hans => format!("内置播放器意外退出（退出码 {code}）"),
                Language::Hant => format!("內建播放器意外結束（結束碼 {code}）"),
                Language::English => {
                    format!("Built-in player exited unexpectedly (exit code {code})")
                }
            }
        } else {
            match language {
                Language::Hans => format!("内置播放器启动后退出（退出码 {code}）"),
                Language::Hant => format!("內建播放器啟動後結束（結束碼 {code}）"),
                Language::English => {
                    format!("Built-in player exited during startup (exit code {code})")
                }
            }
        }
    } else if failure.timed_out {
        match language {
            Language::Hans => "内置播放器启动超时，未建立播放连接".to_owned(),
            Language::Hant => "內建播放器啟動逾時，未建立播放連線".to_owned(),
            Language::English => "Built-in player timed out before playback was ready".to_owned(),
        }
    } else {
        match language {
            Language::Hans => "内置播放器未能正常启动".to_owned(),
            Language::Hant => "內建播放器未能正常啟動".to_owned(),
            Language::English => "Built-in player could not start".to_owned(),
        }
    };
    let tail = failure.stderr_tail.trim();
    if tail.is_empty() {
        reason
    } else {
        format!("{reason} · {tail}")
    }
}

/// 应用级内置播放器实体（由 `MainWindow` 持有到应用退出）。
pub struct Player {
    runtime_base: PathBuf,
    next_gen: u64,
    active: Option<ActiveSession>,
    reapers: Vec<std::thread::JoinHandle<()>>,
    last_failure: Option<PlayerStartupFailure>,
    next_failure_seq: u64,
    last_theme: Theme,
    last_language: Language,
}

impl Player {
    pub fn new(data_dir: &Path, theme: Theme, language: Language) -> Self {
        Self {
            runtime_base: data_dir.join("player-run"),
            next_gen: 1,
            active: None,
            reapers: Vec::new(),
            last_failure: None,
            next_failure_seq: 1,
            last_theme: theme,
            last_language: language,
        }
    }

    fn retire_session(&mut self, session: ActiveSession) {
        session.host_stopping.store(true, Ordering::Release);
        self.reapers.retain(|h| !h.is_finished());
        if let Some(handle) = terminate_in_background(session) {
            self.reapers.push(handle);
        }
    }

    /// 当前活跃的内置播放状态（未播放时为 `None`）。
    pub fn snapshot(&self) -> Option<&PlayerSnapshot> {
        self.active.as_ref().map(|s| &s.snapshot)
    }

    /// 最近一次尚未关闭的内置播放器启动失败记录。
    pub fn startup_failure(&self) -> Option<&PlayerStartupFailure> {
        self.last_failure.as_ref()
    }

    /// 指定任务最近一次尚未关闭的内置播放器启动失败记录。
    pub fn startup_failure_for(&self, task_id: TaskId) -> Option<&PlayerStartupFailure> {
        self.last_failure.as_ref().filter(|f| f.task_id == task_id)
    }

    /// 清除最近一次内置播放器启动失败提示。
    pub fn clear_startup_failure(&mut self, cx: &mut Context<Self>) {
        if self.last_failure.take().is_some() {
            cx.notify();
        }
    }

    /// 当前是否正在播放指定任务。
    pub fn is_playing(&self, task_id: TaskId) -> bool {
        self.active
            .as_ref()
            .is_some_and(|s| s.snapshot.task_id == task_id)
    }

    /// 按用户设置的播放器模式开始或切换边下边播。
    ///
    /// 返回说明文案（外部模式返回已拉起的播放器名，内置模式返回 `None` 静默直接弹出窗口）。
    pub fn play_stream(
        &mut self,
        req: PlayRequest,
        cx: &mut Context<Self>,
    ) -> Result<Option<String>, String> {
        let PlayRequest {
            task_id,
            file_index,
            title,
            stream_url,
            mode,
            override_external,
            is_dynamic_hls,
            uses_stream_token,
            theme,
            language,
        } = req;
        self.last_theme = theme;
        self.last_language = language;
        // 先检查已打开的内置播放窗是否仍然存活，再清除本次播放前的旧失败记录
        self.reap_exited(cx);
        self.last_failure = None;

        if let Some(external) = override_external {
            launch_external(&external, &stream_url)?;
            return Ok(Some(external.name.to_owned()));
        }

        if mode == StreamPlayerMode::External {
            let Some(external) = detect_external_player() else {
                return Err(tr!(
                    "未检测到 IINA、PotPlayer、VLC 或 mpv，可复制本机流地址手动打开，或在「设置 → 下载」切回内置播放器",
                    "未偵測到 IINA、PotPlayer、VLC 或 mpv，可複製本機串流位址手動開啟，或在「設定 → 下載」切回內建播放器",
                    "No external player (IINA, PotPlayer, VLC or mpv) detected. Copy the stream URL or switch back to the built-in player in Settings → Download."
                )
                .to_owned());
            };
            launch_external(&external, &stream_url)?;
            return Ok(Some(external.name.to_owned()));
        }

        if let Some(active) = &mut self.active {
            let same_stream =
                active.snapshot.task_id == task_id && active.snapshot.file_index == file_index;
            if same_stream {
                if active
                    .cmd_tx
                    .send(encode_command(json!(["script-message", "solen-focus"])))
                    .is_ok()
                {
                    return Ok(None);
                }
                // IPC 通道已断但断连事件尚未消费：清理旧会话并重新拉起播放窗
                if let Some(stale) = self.active.take() {
                    self.retire_session(stale);
                }
            } else {
                // 无缝切流：复用已打开的窗口并通过私有 IPC 替换流地址与标题；通道已断时自动重建
                let cmds = [
                    encode_command(json!(["script-message", "solen-theme", theme_key(theme)])),
                    encode_command(json!(["script-message", "solen-lang", language.tag()])),
                    encode_command(json!(["script-message", "solen-title", title])),
                    encode_command(json!(["script-message", "solen-resume-at", "0"])),
                    encode_command(json!(["loadfile", stream_url, "replace"])),
                    encode_command(json!(["set_property", "pause", false])),
                    encode_command(json!(["script-message", "solen-focus"])),
                ];
                let mut sent_all = true;
                for cmd in cmds {
                    if active.cmd_tx.send(cmd).is_err() {
                        sent_all = false;
                        break;
                    }
                }
                if sent_all {
                    active.snapshot.task_id = task_id;
                    active.snapshot.file_index = file_index;
                    active.snapshot.title = title;
                    active.snapshot.is_dynamic_hls = is_dynamic_hls;
                    active.snapshot.uses_stream_token = uses_stream_token;
                    active.snapshot.position_secs = None;
                    active.snapshot.duration_secs = None;
                    active.snapshot.paused = false;
                    active.snapshot.buffering = true;
                    cx.notify();
                    return Ok(None);
                }
                if let Some(stale) = self.active.take() {
                    self.retire_session(stale);
                }
            }
        }

        self.spawn_builtin(
            PlayRequest {
                task_id,
                file_index,
                title,
                stream_url,
                mode,
                override_external: None,
                is_dynamic_hls,
                uses_stream_token,
                theme,
                language,
            },
            cx,
        )?;
        Ok(None)
    }

    /// 动态 HLS 边下边播期间任务完成：保留当前进度与暂停状态，经私有 IPC 无缝接力到完整成品 Range 流，
    /// 避免 `.hsdl` 任务目录清理中断播放，并立即解锁全片进度条拖动。
    pub fn upgrade_to_finished_stream(
        &mut self,
        stream_url: String,
        title: String,
        cx: &mut Context<Self>,
    ) {
        let Some(active) = &mut self.active else {
            return;
        };
        if !active.snapshot.is_dynamic_hls {
            return;
        }
        let was_paused = active.snapshot.paused;
        // 统一使用 3 参数 loadfile + 脚本消息 solen-resume-at，兼容 Linux 发行版 mpv 0.35–0.37 及内置 0.42+
        let resume_arg = match active.snapshot.position_secs {
            Some(pos) if pos > 0.5 => format!("{pos:.3}"),
            _ => "0".to_owned(),
        };
        let cmds = [
            encode_command(json!(["script-message", "solen-title", title])),
            encode_command(json!(["script-message", "solen-resume-at", resume_arg])),
            encode_command(json!(["loadfile", stream_url, "replace"])),
            encode_command(json!(["set_property", "pause", was_paused])),
        ];
        let mut ok = true;
        for cmd in cmds {
            if active.cmd_tx.send(cmd).is_err() {
                ok = false;
                break;
            }
        }
        if ok {
            active.snapshot.title = title;
            active.snapshot.is_dynamic_hls = false;
            active.snapshot.uses_stream_token = true;
            cx.notify();
        }
    }

    fn spawn_builtin(&mut self, req: PlayRequest, cx: &mut Context<Self>) -> Result<(), String> {
        let PlayRequest {
            task_id,
            file_index,
            title,
            stream_url,
            mode: _,
            override_external: _,
            is_dynamic_hls,
            uses_stream_token,
            theme,
            language,
        } = req;
        let builtin = locate_builtin()?;
        let files = SessionFiles::create(&self.runtime_base, SOLEN_OSC_LUA)?;

        let mut cmd = Command::new(&builtin.executable);
        if let Some(icd) = &builtin.vulkan_icd {
            cmd.env("VK_ICD_FILENAMES", icd);
        }
        // 安全红线：绝不将含 128-bit token 的 stream_url 放入 argv！
        // 严禁原生老旧 OSC，全程启用无边框现代窗口与硬件加速解码。
        cmd.args([
            "--no-config",
            "--load-scripts=no",
            "--osc=no",
            "--osd-bar=no",
            "--osd-level=0",
            "--ytdl=no",
            "--idle=yes",
            "--force-window=immediate",
            "--no-border",
            "--keep-open=yes",
            "--hwdec=auto-safe",
            "--autofit=68%x68%",
            "--autofit-smaller=480x270",
            "--autofit-larger=82%x82%",
            "--geometry=50%:50%",
            "--cache=yes",
            "--demuxer-max-bytes=64MiB",
            "--demuxer-max-back-bytes=16MiB",
            "--sub-auto=fuzzy",
            "--sub-font=sans-serif",
            "--sub-font-size=40",
            "--sub-border-size=2.0",
            "--sub-shadow-offset=1",
            "--sub-margin-y=144",
            "--title=Solen",
        ]);
        cmd.arg(format!("--input-ipc-server={}", files.ipc_endpoint));
        cmd.arg(format!("--script={}", files.script_path.display()));
        cmd.arg(format!(
            "--script-opts=solen-theme={},solen-lang={}",
            theme_key(theme),
            language.tag()
        ));

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                files.cleanup();
                tr_format!(
                    "无法启动内置播放器：{error}",
                    "無法啟動內建播放器：{error}",
                    "Could not start the built-in player. {error}"
                )
            })?;
        let stderr_tail = Arc::new(StderrTail::spawn(child.stderr.take()));

        let generation = self.next_gen;
        self.next_gen = self.next_gen.wrapping_add(1);

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<RawCommand>();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel::<MpvEvent>();

        // 握手后首批次通过私有 IPC 推送属性订阅、标题与流地址（零命令行泄露）
        let initial_commands = vec![
            encode_observe(1, "pause"),
            encode_observe(2, "time-pos"),
            encode_observe(3, "duration"),
            encode_observe(4, "ontop"),
            encode_observe(5, "paused-for-cache"),
            encode_observe(6, "speed"),
            encode_observe(7, "eof-reached"),
            encode_command(json!(["script-message", "solen-title", title])),
            encode_command(json!(["loadfile", stream_url, "replace"])),
        ];

        let child_arc = Arc::new(Mutex::new(child));
        let child_for_ipc = child_arc.clone();
        let cached_exit = Arc::new(Mutex::new(None));
        let cached_exit_for_ipc = cached_exit.clone();
        let stderr_for_ipc = stderr_tail.clone();
        let ipc_connected = Arc::new(AtomicBool::new(false));
        let connected_for_ipc = ipc_connected.clone();
        let host_stopping = Arc::new(AtomicBool::new(false));
        let host_stopping_for_ipc = host_stopping.clone();
        let endpoint = files.ipc_endpoint.clone();
        let ipc_thread = match std::thread::Builder::new()
            .name("solen-player-ipc".to_owned())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    let _ = event_tx.send(MpvEvent::StartupFailed(StartupFailure {
                        exit_code: None,
                        signal: None,
                        timed_out: false,
                        after_connect: false,
                        stderr_tail: String::new(),
                    }));
                    return;
                };
                rt.block_on(ipc::run_ipc_session(IpcSession {
                    endpoint,
                    initial_commands,
                    child: child_for_ipc,
                    cached_exit: cached_exit_for_ipc,
                    stderr: stderr_for_ipc,
                    connected: connected_for_ipc,
                    host_stopping: host_stopping_for_ipc,
                    cmd_rx,
                    event_tx,
                }));
            }) {
            Ok(handle) => handle,
            Err(error) => {
                if let Ok(mut c) = child_arc.lock() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                files.cleanup();
                return Err(tr_format!(
                    "无法启动播放器通信线程：{error}",
                    "無法啟動播放器通訊執行緒：{error}",
                    "Could not start player IPC thread. {error}"
                ));
            }
        };

        let event_pump = cx.spawn(async move |this, cx| {
            while let Some(event) = event_rx.recv().await {
                let keep_going = this
                    .update(cx, |this, cx| this.apply_event(generation, event, cx))
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        });

        self.active = Some(ActiveSession {
            generation,
            snapshot: PlayerSnapshot {
                task_id,
                file_index,
                title,
                is_dynamic_hls,
                uses_stream_token,
                paused: false,
                buffering: true,
                ontop: false,
                position_secs: None,
                duration_secs: None,
                speed: 1.0,
            },
            child: child_arc,
            cached_exit,
            stderr: stderr_tail,
            ipc_connected,
            host_stopping,
            files,
            cmd_tx,
            ipc_thread: Some(ipc_thread),
            _event_pump: event_pump,
        });
        cx.notify();
        Ok(())
    }

    fn record_failure(&mut self, task_id: TaskId, failure: StartupFailure) {
        let seq = self.next_failure_seq;
        self.next_failure_seq = self.next_failure_seq.wrapping_add(1);
        self.last_failure = Some(PlayerStartupFailure {
            seq,
            task_id,
            failure,
            fallback_external: detect_external_player(),
        });
    }

    fn apply_event(&mut self, generation: u64, event: MpvEvent, cx: &mut Context<Self>) -> bool {
        let Some(active) = &mut self.active else {
            return false;
        };
        if active.generation != generation {
            return false;
        }
        match event {
            MpvEvent::Paused(v) => active.snapshot.paused = v,
            MpvEvent::TimePos(v) => active.snapshot.position_secs = v,
            MpvEvent::Duration(v) => active.snapshot.duration_secs = v,
            MpvEvent::Ontop(v) => active.snapshot.ontop = v,
            MpvEvent::Buffering(v) => active.snapshot.buffering = v,
            MpvEvent::Speed(v) => active.snapshot.speed = v,
            MpvEvent::Eof(eof) => {
                if eof {
                    active.snapshot.paused = true;
                    active.snapshot.buffering = false;
                }
            }
            MpvEvent::Closed => {
                if let Some(session) = self.active.take() {
                    self.retire_session(session);
                }
                cx.notify();
                return false;
            }
            MpvEvent::StartupFailed(failure) => {
                let task_id = active.snapshot.task_id;
                if let Some(session) = self.active.take() {
                    self.retire_session(session);
                }
                self.record_failure(task_id, failure);
                cx.notify();
                return false;
            }
        }
        cx.notify();
        true
    }

    fn reap_exited(&mut self, cx: &mut Context<Self>) {
        let exited_status = self
            .active
            .as_ref()
            .and_then(|session| poll_child_exit(&session.child, &session.cached_exit));
        if let Some(status) = exited_status
            && let Some(session) = self.active.take()
        {
            if !session.host_stopping.load(Ordering::Acquire) && is_abnormal_exit(status) {
                let failure = startup_failure_from_status(
                    status,
                    session.stderr.snapshot_clean(Duration::from_millis(50)),
                    session.ipc_connected.load(Ordering::Acquire),
                );
                self.record_failure(session.snapshot.task_id, failure);
            }
            self.retire_session(session);
            cx.notify();
        }
    }

    /// 切换暂停/继续。
    pub fn toggle_pause(&mut self) {
        if let Some(active) = &self.active {
            let _ = active
                .cmd_tx
                .send(encode_command(json!(["cycle", "pause"])));
            let _ = active
                .cmd_tx
                .send(encode_command(json!(["script-message", "solen-wake"])));
        }
    }

    /// 切换小窗置顶（经脚本消息清除可能进行中的聚焦脉冲，确保绝不被脉冲回写覆盖）。
    pub fn toggle_ontop(&mut self) {
        if let Some(active) = &self.active {
            let next = if active.snapshot.ontop { "off" } else { "on" };
            let _ = active.cmd_tx.send(encode_command(json!([
                "script-message",
                "solen-ontop",
                next
            ])));
            let _ = active
                .cmd_tx
                .send(encode_command(json!(["script-message", "solen-wake"])));
        }
    }

    /// 聚焦已打开的播放窗口到前台并唤醒控制栏（置顶脉冲由播放窗内脚本原子管理，绝不覆盖用户手动置顶）。
    pub fn focus_window(&mut self) {
        if let Some(active) = &self.active {
            let _ = active
                .cmd_tx
                .send(encode_command(json!(["script-message", "solen-focus"])));
        }
    }

    /// 实时同步 Solen 主题到正在打开的播放窗。
    pub fn set_theme(&mut self, theme: Theme) {
        self.last_theme = theme;
        if let Some(active) = &self.active {
            let _ = active.cmd_tx.send(encode_command(json!([
                "script-message",
                "solen-theme",
                theme_key(theme)
            ])));
        }
    }

    /// 实时同步 Solen 界面语言到正在打开的播放窗。
    pub fn set_language(&mut self, language: Language) {
        self.last_language = language;
        if let Some(active) = &self.active {
            let _ = active.cmd_tx.send(encode_command(json!([
                "script-message",
                "solen-lang",
                language.tag()
            ])));
        }
    }

    /// 主动停止播放并关闭播放窗。
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(session) = self.active.take() {
            self.retire_session(session);
            cx.notify();
        }
    }

    /// 当任务被放弃或删除时，若正播放该任务则立即关闭播放窗。
    pub fn stop_if_task(&mut self, task_id: TaskId, cx: &mut Context<Self>) {
        if self.is_playing(task_id) {
            self.stop(cx);
        }
    }

    /// 当 BT 任务动态取消勾选了当前播放文件时，立即关闭播放窗。
    pub fn stop_if_torrent_unwanted(
        &mut self,
        task_id: TaskId,
        wanted: &[i32],
        cx: &mut Context<Self>,
    ) {
        let should_stop = self.active.as_ref().is_some_and(|s| {
            s.snapshot.task_id == task_id
                && s.snapshot
                    .file_index
                    .is_some_and(|idx| !wanted.contains(&idx))
        });
        if should_stop {
            self.stop(cx);
        }
    }

    /// 应用退出时同步优雅关闭播放窗并回收全部后台回收线程（零残留）。
    pub fn shutdown_blocking(&mut self) {
        if let Some(session) = self.active.take() {
            terminate_and_clean(session);
        }
        for handle in self.reapers.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shutdown_blocking();
    }
}

fn terminate_in_background(session: ActiveSession) -> Option<std::thread::JoinHandle<()>> {
    struct FallbackGuard(Option<ActiveSession>);
    impl Drop for FallbackGuard {
        fn drop(&mut self) {
            if let Some(session) = self.0.take() {
                terminate_and_clean(session);
            }
        }
    }

    let mut guard = FallbackGuard(Some(session));
    // 交互期关闭放到后台线程执行，避免 `kill/wait/join` 或优雅退出等待阻塞 GPUI 主线程；
    // 若系统线程创建失败，由 `FallbackGuard::drop` 同步兜底回收子进程与临时目录。
    std::thread::Builder::new()
        .name("solen-player-reap".to_owned())
        .spawn(move || {
            if let Some(session) = guard.0.take() {
                terminate_and_clean(session);
            }
        })
        .ok()
}

fn terminate_and_clean(mut session: ActiveSession) {
    session.host_stopping.store(true, Ordering::Release);
    let graceful = session.ipc_connected.load(Ordering::Acquire);
    let _ = session.cmd_tx.send(encode_command(json!(["quit"])));
    drop(session.cmd_tx);
    if let Ok(mut child) = session.child.lock() {
        if graceful {
            let deadline = Instant::now() + GRACEFUL_QUIT_TIMEOUT;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        } else if !matches!(child.try_wait(), Ok(Some(_))) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    if let Some(handle) = session.ipc_thread.take() {
        let _ = handle.join();
    }
    session.files.cleanup();
}

fn theme_key(theme: Theme) -> &'static str {
    match theme {
        Theme::Eclipse => "eclipse",
        Theme::BloodMoon => "blood_moon",
    }
}
