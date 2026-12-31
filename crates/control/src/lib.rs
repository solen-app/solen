//! 控制协议：外部程序在本机经 WebSocket 控制应用，信封为 JSON-RPC 2.0，用法见 README.md。只监听
//! 127.0.0.1；带 `Origin` 头的连接（浏览器里的网页发起的）一律拒绝，其余先凭令牌通过鉴权。

pub mod aria2;
mod call;
pub mod mcp;
mod queue;
mod rpc;
mod server;
mod session;
mod wire;

pub use aria2::{Aria2Options, Aria2Server};
pub use mcp::{
    ERR_PERMISSION_DENIED, ERR_UNAVAILABLE, MCP_PROTOCOL_VERSION, McpOptions, McpServer,
    run_mcp_stdio_bridge, run_mcp_stdio_bridge_io,
};
pub use server::{Options, Server, StartError, forget, new_token};

use tokio::sync::oneshot;

/// 协议的版本；只在不兼容时加一。
pub const PROTOCOL: u32 = 1;

/// `app.diskAccessGuide` 的控制动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskAccessGuideAction {
    Status,
    Open {
        task: solen_app::TaskId,
        open_system_settings: bool,
    },
    Close,
    Recheck,
    SwitchToLogin,
    Relaunch,
}

/// `app.diskAccessGuide` 返回的只读状态快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskAccessGuideStatus {
    pub supported: bool,
    pub open: bool,
    pub task_id: Option<solen_app::TaskId>,
    pub needs_relaunch: bool,
    pub denied_reason: Option<String>,
    pub draggable_app_path: Option<String>,
    pub opened_system_settings: bool,
    pub window_number: Option<i64>,
}

/// `app.navigate` 的桌面主窗口视图切换动作（供外部控制客户端与隔离端到端验收使用）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WindowNavigateAction {
    /// 顶层功能区分段：`"download"`、`"video"` 或 `"places"`/`"browse"`
    pub section: Option<String>,
    /// 切换到 `"video"` 时是否打开同构多源实例管理弹窗及对应页签（`"video"` / `"torrent"`）
    pub video_instances_modal: Option<bool>,
    pub video_instances_tab: Option<String>,
    /// 影视作品详情页签（`"online"` / `"magnet"` / `"wall"`）
    pub video_work_tab: Option<String>,
    /// 影视页切换至指定片源实例（`"all"` 或实例 ID / 名称）
    pub video_source: Option<String>,
    /// 影视页选中指定一级分类（`"all"` / `"follow"` / 分类 ID 或名称）
    pub video_category: Option<String>,
    /// 影视页内即时搜索词（空串清空搜索）
    pub video_search: Option<String>,
    /// 影视作品详情页是否开启批量多选下载模式
    pub video_batch_mode: Option<bool>,
    /// 影视页是否显示已标记成人片源
    pub video_show_adult: Option<bool>,
    /// 影视页是否展开片源切换下拉面板
    pub video_source_dropdown: Option<bool>,
    /// 影视页是否展开平铺大站全部分类矩阵浮层
    pub video_flat_categories: Option<bool>,
    /// 影视海报墙纵向滚动位移（逻辑像素，用于端到端滚屏验收）
    pub video_scroll_y: Option<f32>,
    /// 运行时临时切换界面语言（`"zh-Hans"` / `"zh-Hant"` / `"en"`）
    pub locale: Option<String>,
    /// 切换到 `"places"` 时定位到的插件编号与可选账户编号
    pub plugin_id: Option<String>,
    pub account_id: Option<String>,
    /// 是否打开（`Some(true)`）或关闭（`Some(false)`）`⌘K` 统一浮层
    pub cmdk_open: Option<bool>,
    /// 打开 `⌘K` 时填入的查询词或粘贴网址
    pub cmdk_query: Option<String>,
    /// 是否打开（`Some(true)`）插件管理覆层（`places_category` 为 true 时聚焦「位置与存储」分类）
    pub plugins_open: Option<bool>,
    pub places_category: bool,
    /// 是否打开（`Some(true)`）或关闭（`Some(false)`）离线无损工具箱覆层
    pub toolbox_open: Option<bool>,
    /// 打开无损工具箱时预加载的本地媒体文件路径
    pub toolbox_path: Option<std::path::PathBuf>,
    /// 选中并展示指定的下载任务编号
    pub task_id: Option<solen_app::TaskId>,
    /// 选中并展示指定的直播预约编号（`等待开播` 舞台）
    pub live_reservation_id: Option<solen_app::LiveReservationId>,
    /// 是否回到新建下载首页（清除左栏当前选中任务/批次/直播预约）
    pub home: Option<bool>,
    /// 打开或关闭指定的首页模式或浮动下拉菜单（如 `"none"`、`"home-download"`、`"standby-postprocess"`、`"live-reservation"`、`"live-poll-interval"`、`"live-segment"`、`"live-postprocess"`、`"live-window"`、`"done-media-process"`）
    pub popover: Option<String>,
    /// 在当前选轨舞台或 `⌘K` 选轨浮层中展开或收起时间段裁切控件
    pub clip_open: Option<bool>,
    /// 填入时间段裁切的起始/结束时刻文本
    pub clip_start: Option<String>,
    pub clip_end: Option<String>,
    /// 在已完成点播任务舞台中展开或收起零视频流量「补充字幕」面板
    pub append_subtitles_open: Option<bool>,
    /// 可选调整主窗口视口宽高（逻辑像素）
    pub resize: Option<(f32, f32)>,
}

/// `app.navigate` 返回的当前主窗口界面快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowNavigateStatus {
    pub supported: bool,
    pub section: String,
    pub cmdk_open: bool,
    pub overlay: String,
}

/// 服务之外、由应用做的事。
pub trait Host: Send + Sync + 'static {
    /// 退出应用；`force` 为有任务在运行时也退出（它们暂停）。结果在应用开始退出之前给出。
    fn quit(&self, force: bool) -> oneshot::Receiver<Quitting>;

    /// 导出诊断包时补充的宿主环境信息（便携模式、渲染状态、主目录）；默认返回空上下文。
    fn diagnostics_context(&self) -> solen_app::DiagnosticsContext {
        solen_app::DiagnosticsContext::default()
    }

    /// 驱动或查询桌面主窗口当前所在功能区、`⌘K` 浮层与插件管理覆层状态；无界面宿主返回 `supported: false`。
    fn navigate_window(
        &self,
        _action: WindowNavigateAction,
    ) -> oneshot::Receiver<Result<WindowNavigateStatus, String>> {
        let (reply, receiver) = oneshot::channel();
        let _ignored = reply.send(Ok(WindowNavigateStatus {
            supported: false,
            section: "download".to_owned(),
            cmdk_open: false,
            overlay: "none".to_owned(),
        }));
        receiver
    }

    /// 查询或驱动 macOS「完全磁盘访问权限」原生引导悬浮窗；非 macOS 或无界面宿主返回 `supported: false`。
    fn disk_access_guide(
        &self,
        action: DiskAccessGuideAction,
    ) -> oneshot::Receiver<Result<DiskAccessGuideStatus, String>> {
        let (reply, receiver) = oneshot::channel();
        let outcome = match action {
            DiskAccessGuideAction::Status => Ok(DiskAccessGuideStatus {
                supported: false,
                open: false,
                task_id: None,
                needs_relaunch: false,
                denied_reason: None,
                draggable_app_path: None,
                opened_system_settings: false,
                window_number: None,
            }),
            _ => Err("当前环境不支持 macOS 完全磁盘访问权限引导".to_owned()),
        };
        let _ignored = reply.send(outcome);
        receiver
    }
}

/// 要应用退出的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Quitting {
    /// 在退出；有任务要暂停时等它们停下，其间出了要用户处理的事会取消
    Leaving,
    /// 有 `tasks` 个任务在运行，没有退出；`recording` 为其中有在录的直播
    Busy { tasks: usize, recording: bool },
    /// 有任务的状态写不进存储（原因），没有退出
    Unsaved(String),
    /// 应用正在问用户要不要退出，由用户定
    Asking,
}

/// 读一条请求（含首条 `auth` 与鉴权之后的全部方法），读得出即为真：供模糊测试从外部走到解析。
#[doc(hidden)]
pub fn parses(text: &str) -> bool {
    rpc::parse(text).is_ok_and(|request| {
        if request.method == "auth" {
            call::read::<call::Auth>(request.params).is_ok()
        } else {
            call::Call::parse(request).is_ok()
        }
    })
}
