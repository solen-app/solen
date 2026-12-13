//! 跨引擎全局下载限速分配与插件下载本地限速中转。
//!
//! 三个下载通道各自执行自己的限速：
//! 1. `hs-m3u8-core::Engine`（文件、点播 HLS、云离线、走自有引擎的网页视频）
//! 2. `libtorrent` 会话（BT 下载）
//! 3. `solen_relay::Relay`（经由插件 `download` 操作下载的网页视频）
//!
//! 直播录制不受总限速约束但计入总速度；分配器先从总限速扣除在录直播的估算码率，再将剩余预算按实际吞吐分配给活跃的非直播通道。

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use hs_m3u8_core::{Proxy, Url};
use solen_relay::{Relay, Report, Route, SpeedLimit, Upstream};
use tokio::sync::Notify;

use super::lock;
use crate::TaskId;

/// 直播码率占满总限速时，仍给非直播通道保留的最小限速（1 KiB/s，避免写成 0 = 不限）。
const MIN_FLOOR_BPS: u64 = 1024;

/// 跨引擎速度统计与插件限速中转状态。
pub(super) struct SpeedManager {
    /// 全部插件 `download` 共用的全局限速器。
    plugin_global: Arc<SpeedLimit>,
    /// 活跃中的插件 `download` 个数。
    plugin_active: AtomicUsize,
    /// 活跃中的走自有引擎（`Route::Own`）的网页视频下载个数。
    core_web_active: AtomicUsize,
    /// 非直播核心任务累计收到的字节数（供 1 秒采样算实际吞吐）。
    core_bytes: AtomicU64,
    /// 各 BT 下载任务最新下载速度（字节每秒）。
    bt_rates: Mutex<HashMap<TaskId, u64>>,
    /// 各正在录制的直播任务最新码率估算（字节每秒）。
    live_rates: Mutex<HashMap<TaskId, u64>>,
    /// 设置变更或通道起停时立即唤醒分配循环。
    wake: Notify,
}

impl SpeedManager {
    pub(super) fn new() -> Self {
        Self {
            plugin_global: SpeedLimit::new(None),
            plugin_active: AtomicUsize::new(0),
            core_web_active: AtomicUsize::new(0),
            core_bytes: AtomicU64::new(0),
            bt_rates: Mutex::new(HashMap::new()),
            live_rates: Mutex::new(HashMap::new()),
            wake: Notify::new(),
        }
    }

    pub(super) fn notify(&self) {
        self.wake.notify_one();
    }

    pub(super) async fn notified(&self) {
        self.wake.notified().await;
    }

    pub(super) fn record_core_bytes(&self, delta: u64) {
        if delta > 0 {
            self.core_bytes.fetch_add(delta, Ordering::Relaxed);
        }
    }

    pub(super) fn take_core_bytes(&self) -> u64 {
        self.core_bytes.swap(0, Ordering::Relaxed)
    }

    pub(super) fn set_bt_rate(&self, id: TaskId, bps: u64) {
        lock(&self.bt_rates).insert(id, bps);
    }

    pub(super) fn clear_bt_rate(&self, id: TaskId) {
        lock(&self.bt_rates).remove(&id);
    }

    pub(super) fn bt_total_rate(&self) -> u64 {
        lock(&self.bt_rates).values().copied().sum()
    }

    pub(super) fn bt_active(&self) -> bool {
        !lock(&self.bt_rates).is_empty()
    }

    pub(super) fn set_live_rate(&self, id: TaskId, bps: u64) {
        lock(&self.live_rates).insert(id, bps);
    }

    pub(super) fn clear_live_rate(&self, id: TaskId) {
        lock(&self.live_rates).remove(&id);
    }

    pub(super) fn live_total_rate(&self) -> u64 {
        lock(&self.live_rates).values().copied().sum()
    }

    pub(super) fn is_live_active(&self, id: TaskId) -> bool {
        lock(&self.live_rates).contains_key(&id)
    }

    pub(super) fn plugin_global(&self) -> Arc<SpeedLimit> {
        self.plugin_global.clone()
    }

    pub(super) fn enter_core_web(self: &Arc<Self>) -> CoreWebGuard {
        self.core_web_active.fetch_add(1, Ordering::Relaxed);
        self.notify();
        CoreWebGuard {
            manager: self.clone(),
        }
    }

    pub(super) fn core_web_active(&self) -> bool {
        self.core_web_active.load(Ordering::Relaxed) > 0
    }

    pub(super) fn plugin_transferred(&self) -> u64 {
        self.plugin_global.transferred()
    }

    pub(super) fn plugin_active(&self) -> bool {
        self.plugin_active.load(Ordering::Relaxed) > 0
    }

    /// 为一次插件 `download` 启动受宿主限速控制的本机代理中转；释放返回值时自动停中转并递减计数。
    pub(super) fn start_plugin_relay(
        self: &Arc<Self>,
        upstream_proxy: &Proxy,
        task_limit: Arc<SpeedLimit>,
    ) -> Result<PluginRelay, String> {
        let upstream = upstream_proxy.clone();
        let route: Route = Arc::new(move |target| {
            let url = format!(
                "{}://{}:{}/",
                if target.tunnel { "https" } else { "http" },
                target.host,
                target.port
            );
            match &upstream {
                Proxy::Direct => Ok(Upstream::Direct),
                Proxy::Url(proxy) => Ok(Upstream::Proxy(proxy.clone())),
                Proxy::System => match hs_m3u8_core::system_proxy() {
                    Ok(Some(system)) => match Url::parse(&url)
                        .ok()
                        .and_then(|parsed| system.proxy_for(&parsed).cloned())
                    {
                        Some(proxy) => Ok(Upstream::Proxy(proxy)),
                        None => Ok(Upstream::Direct),
                    },
                    Ok(None) | Err(_) => Ok(Upstream::Direct),
                },
            }
        });
        let report: Report = Arc::new(|_, _| {});
        let relay =
            Relay::start_throttled(route, report, vec![self.plugin_global.clone(), task_limit])?;
        let url = Url::parse(&format!("http://127.0.0.1:{}", relay.port()))
            .expect("127.0.0.1 代理地址总是合法 URL");
        self.plugin_active.fetch_add(1, Ordering::Relaxed);
        self.notify();
        Ok(PluginRelay {
            _relay: relay,
            url,
            manager: self.clone(),
        })
    }
}

/// 一次插件 `download` 的本地限速代理句柄，释放时停止监听并通知分配器重算。
pub(super) struct PluginRelay {
    _relay: Relay,
    url: Url,
    manager: Arc<SpeedManager>,
}

impl PluginRelay {
    pub(super) fn proxy_url(&self) -> &Url {
        &self.url
    }
}

impl Drop for PluginRelay {
    fn drop(&mut self) {
        self.manager.plugin_active.fetch_sub(1, Ordering::Relaxed);
        self.manager.notify();
    }
}

/// 网页视频经由自有核心引擎（`Route::Own`）下载的活跃计数守卫。
pub(super) struct CoreWebGuard {
    manager: Arc<SpeedManager>,
}

impl Drop for CoreWebGuard {
    fn drop(&mut self) {
        self.manager.core_web_active.fetch_sub(1, Ordering::Relaxed);
        self.manager.notify();
    }
}

/// 将全局下载限速 `global` 扣除在录直播码率 `live_bps` 后，分配给三个通道 `[core, bt, plugin]`。
///
/// 返回的每项都是大于 0 的字节每秒上限（仅对活跃通道有意义，非活跃通道仍给一个保守上限防突发）。
pub(super) fn allocate_budgets(
    global: u64,
    live_bps: u64,
    active: [bool; 3],
    actual: [u64; 3],
) -> [NonZeroU64; 3] {
    let budget = global.saturating_sub(live_bps).max(MIN_FLOOR_BPS);
    let active_count = active.into_iter().filter(|&on| on).count();
    let nz = |v: u64| NonZeroU64::new(v.max(MIN_FLOOR_BPS)).expect("MIN_FLOOR_BPS > 0");
    if active_count <= 1 {
        let cap = nz(budget);
        return [cap, cap, cap];
    }
    // 每个活跃通道先保底 floor，剩余部分按实际吞吐比例加权（吃不满的自然把余量让给需要的通道）
    let floor = (budget / (active_count as u64 * 4)).max(MIN_FLOOR_BPS);
    let distributable = budget.saturating_sub(floor * active_count as u64);
    let total_actual: u64 = (0..3)
        .filter(|&i| active[i])
        .map(|i| actual[i].max(MIN_FLOOR_BPS))
        .sum();
    let mut out = [nz(MIN_FLOOR_BPS); 3];
    for i in 0..3 {
        if !active[i] {
            out[i] = nz(floor);
            continue;
        }
        let share = if total_actual == 0 {
            distributable / active_count as u64
        } else {
            let weight = actual[i].max(MIN_FLOOR_BPS);
            (u128::from(distributable) * u128::from(weight) / u128::from(total_actual)) as u64
        };
        out[i] = nz(floor + share);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_active_channel_gets_full_budget() {
        let caps = allocate_budgets(10_000_000, 0, [true, false, false], [4_000_000, 0, 0]);
        assert_eq!(caps[0].get(), 10_000_000);
    }

    #[test]
    fn live_rate_is_subtracted_and_floors_when_saturated() {
        let caps = allocate_budgets(
            10_000_000,
            6_000_000,
            [true, false, false],
            [3_000_000, 0, 0],
        );
        assert_eq!(caps[0].get(), 4_000_000);

        let saturated = allocate_budgets(5_000_000, 8_000_000, [true, true, false], [0, 0, 0]);
        assert_eq!(saturated[0].get(), MIN_FLOOR_BPS);
        assert_eq!(saturated[1].get(), MIN_FLOOR_BPS);
    }

    #[test]
    fn multi_channel_allocates_proportionally_with_floor() {
        let caps = allocate_budgets(
            10_000_000,
            0,
            [true, true, false],
            [8_000_000, 2_000_000, 0],
        );
        assert!(caps[0].get() > caps[1].get());
        assert!(caps[1].get() >= 1_250_000);
        let sum = caps[0].get() + caps[1].get();
        assert!((sum as i64 - 10_000_000).abs() <= 2);
    }
}
