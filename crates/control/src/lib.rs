//! 控制协议：外部程序在本机经 WebSocket 控制应用，信封为 JSON-RPC 2.0，用法见 README.md。只监听
//! 127.0.0.1；带 `Origin` 头的连接（浏览器里的网页发起的）一律拒绝，其余先凭令牌通过鉴权。

mod call;
mod queue;
mod rpc;
mod server;
mod session;
mod wire;

pub use server::{Options, Server, StartError, forget, new_token};

use tokio::sync::oneshot;

/// 协议的版本；只在不兼容时加一。
pub const PROTOCOL: u32 = 1;

/// 服务之外、由应用做的事。
pub trait Host: Send + Sync + 'static {
    /// 退出应用；`force` 为有任务在运行时也退出（它们暂停）。结果在应用开始退出之前给出。
    fn quit(&self, force: bool) -> oneshot::Receiver<Quitting>;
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

/// 读一条通过鉴权之后的请求，读得出即为真：供模糊测试从外部走到解析。
#[doc(hidden)]
pub fn parses(text: &str) -> bool {
    rpc::parse(text).is_ok_and(|request| call::Call::parse(request).is_ok())
}
