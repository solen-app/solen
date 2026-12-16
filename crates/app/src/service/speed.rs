//! 跨引擎全局下载限速分配与插件下载本地限速中转。
//!
//! 三个下载通道各自执行自己的限速：
//! 1. `hs-m3u8-core::Engine`（文件、点播 HLS、云离线、走自有引擎的网页视频）
//! 2. `libtorrent` 会话（BT 下载）
//! 3. `solen_relay::Relay`（经由插件 `download` 操作下载的网页视频）
//!
//! 直播录制不受总限速约束但计入总速度；分配器先从总限速扣除在录直播的估算码率，再将剩余预算按实际吞吐分配给活跃的非直播通道。

use std::collections::{BTreeMap, HashMap};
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
/// 活跃但近乎无吞吐（如 0 节点 BT、建连中）的通道保底探测速率（64 KiB/s），
/// 避免空闲通道白白占用 1/(4n) 的高额保底预算拖慢其他下载。
const IDLE_PROBE_BPS: u64 = 64 * 1024;

struct MultiplexTaskEntry {
    plugin_id: String,
    slot_key: solen_plugin::SlotKey,
    limit: Option<NonZeroU64>,
}

/// 跨引擎速度统计与插件限速中转状态。
pub(super) struct SpeedManager {
    /// 区间核对与插件下载共用的宿主限速器。
    plugin_global: Arc<SpeedLimit>,
    /// 协议 2 `multiplex` 常驻进程通过进度帧上报的累计下载字节数。
    multiplex_bytes: AtomicU64,
    /// 当前活跃中的协议 2 `multiplex` 下载任务。
    multiplex_tasks: Mutex<HashMap<TaskId, MultiplexTaskEntry>>,
    /// 共用该通道的区间核对、插件中转和 multiplex 下载总数。
    plugin_active: AtomicUsize,
    /// 活跃中的走自有引擎（`Route::Own`）的网页视频下载个数。
    core_web_active: AtomicUsize,
    /// 非直播核心任务累计收到的字节数（供 1 秒采样算实际吞吐）。
    core_bytes: AtomicU64,
    /// 各 BT 下载任务最新下载速度（字节每秒）。
    bt_rates: Mutex<HashMap<TaskId, u64>>,
    /// 各正在录制（Recording 阶段）的直播任务在本采样周期内累计收到的字节数。
    live_bytes: Mutex<HashMap<TaskId, u64>>,
    /// 各正在录制直播任务最近一次采样的码率估算（字节每秒）。
    live_rates: Mutex<HashMap<TaskId, u64>>,
    /// 设置变更或通道起停时立即唤醒分配循环。
    wake: Notify,
}

impl SpeedManager {
    pub(super) fn new() -> Self {
        Self {
            plugin_global: SpeedLimit::new(None),
            multiplex_bytes: AtomicU64::new(0),
            multiplex_tasks: Mutex::new(HashMap::new()),
            plugin_active: AtomicUsize::new(0),
            core_web_active: AtomicUsize::new(0),
            core_bytes: AtomicU64::new(0),
            bt_rates: Mutex::new(HashMap::new()),
            live_bytes: Mutex::new(HashMap::new()),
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

    /// 记下正在录制（`Recording` 阶段）的直播任务 `id` 新收到的字节增量。
    pub(super) fn record_live_bytes(&self, id: TaskId, delta: u64) {
        let mut live = lock(&self.live_bytes);
        let entry = live.entry(id).or_insert(0);
        *entry = entry.saturating_add(delta);
    }

    /// 直播任务离开录制阶段或结束时立即清零其码率估算。
    pub(super) fn clear_live_rate(&self, id: TaskId) {
        lock(&self.live_bytes).remove(&id);
        lock(&self.live_rates).remove(&id);
    }

    /// 分配器每周期主动采样各直播录制任务的字节增量，无增量时自动清零，返回总直播码率（字节每秒）。
    pub(super) fn sample_live_rates(&self, elapsed: f64) -> u64 {
        let elapsed = elapsed.max(0.1);
        let samples: Vec<(TaskId, u64)> = {
            let mut live = lock(&self.live_bytes);
            live.iter_mut()
                .map(|(&id, bytes)| (id, std::mem::take(bytes)))
                .collect()
        };
        let mut rates = lock(&self.live_rates);
        rates.clear();
        let mut total = 0u64;
        for (id, bytes) in samples {
            let bps = (bytes as f64 / elapsed) as u64;
            rates.insert(id, bps);
            total = total.saturating_add(bps);
        }
        total
    }

    pub(super) fn is_live_active(&self, id: TaskId) -> bool {
        lock(&self.live_bytes).contains_key(&id)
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
        self.plugin_global
            .transferred()
            .saturating_add(self.multiplex_bytes.load(Ordering::Relaxed))
    }

    pub(super) fn record_multiplex_plugin_bytes(&self, delta: u64) {
        if delta > 0 {
            self.multiplex_bytes.fetch_add(delta, Ordering::Relaxed);
        }
    }

    pub(super) fn enter_multiplex_plugin(
        self: &Arc<Self>,
        id: TaskId,
        plugin_id: String,
        slot_key: solen_plugin::SlotKey,
        limit: Option<NonZeroU64>,
    ) -> MultiplexPluginGuard {
        lock(&self.multiplex_tasks).insert(
            id,
            MultiplexTaskEntry {
                plugin_id,
                slot_key,
                limit,
            },
        );
        self.plugin_active.fetch_add(1, Ordering::Relaxed);
        self.notify();
        MultiplexPluginGuard {
            id,
            manager: self.clone(),
        }
    }

    /// 更新活跃 `multiplex` 下载任务的单任务限速，返回 `(plugin_id, 该插件当前全部在途任务的限速快照)` 供推送 `op: "control"`。
    pub(super) fn update_multiplex_task_limit(
        &self,
        id: TaskId,
        limit: Option<NonZeroU64>,
    ) -> Option<(String, BTreeMap<i64, Option<u64>>)> {
        let mut tasks = lock(&self.multiplex_tasks);
        let entry = tasks.get_mut(&id)?;
        entry.limit = limit;
        let plugin = entry.plugin_id.clone();
        let snapshot = tasks
            .iter()
            .filter(|(_, item)| item.plugin_id == plugin)
            .map(|(tid, item)| (tid.0, item.limit.map(NonZeroU64::get)))
            .collect();
        Some((plugin, snapshot))
    }

    /// 返回当前有活跃 `multiplex` 下载任务的各插件下各常驻进程槽位的并发任务数，以及无状态中转活跃下载数。
    pub(super) fn active_plugin_slot_breakdown(
        &self,
    ) -> (
        HashMap<String, BTreeMap<solen_plugin::SlotKey, usize>>,
        usize,
    ) {
        let tasks = lock(&self.multiplex_tasks);
        let mut by_plugin: HashMap<String, BTreeMap<solen_plugin::SlotKey, usize>> = HashMap::new();
        for item in tasks.values() {
            *by_plugin
                .entry(item.plugin_id.clone())
                .or_default()
                .entry(item.slot_key.clone())
                .or_insert(0) += 1;
        }
        let multiplex_total = tasks.len();
        let total = self.plugin_active.load(Ordering::Relaxed);
        let relay_count = total.saturating_sub(multiplex_total);
        (by_plugin, relay_count)
    }

    pub(super) fn plugin_active(&self) -> bool {
        self.plugin_active.load(Ordering::Relaxed) > 0
    }

    /// 宿主读取的区间校验流量与本地代理使用同一通道，按活跃传输数分配带宽。
    pub(super) fn enter_relay(self: &Arc<Self>) -> RelayGuard {
        self.plugin_active.fetch_add(1, Ordering::Relaxed);
        self.notify();
        RelayGuard {
            manager: self.clone(),
        }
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
        Ok(PluginRelay {
            _relay: relay,
            url,
            _guard: self.enter_relay(),
        })
    }
}

/// 一次插件 `download` 的本地限速代理句柄，释放时停止监听并通知分配器重算。
pub(super) struct PluginRelay {
    _relay: Relay,
    url: Url,
    _guard: RelayGuard,
}

impl PluginRelay {
    pub(super) fn proxy_url(&self) -> &Url {
        &self.url
    }
}

pub(super) struct RelayGuard {
    manager: Arc<SpeedManager>,
}

impl AsRef<SpeedLimit> for RelayGuard {
    fn as_ref(&self) -> &SpeedLimit {
        &self.manager.plugin_global
    }
}

impl Drop for RelayGuard {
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

/// 协议 2 `multiplex` 插件 `download` 的活跃计数守卫，释放时自动移除任务记录并唤醒分配器。
pub(super) struct MultiplexPluginGuard {
    id: TaskId,
    manager: Arc<SpeedManager>,
}

impl Drop for MultiplexPluginGuard {
    fn drop(&mut self) {
        lock(&self.manager.multiplex_tasks).remove(&self.id);
        self.manager.plugin_active.fetch_sub(1, Ordering::Relaxed);
        self.manager.notify();
    }
}

/// 将全局下载限速 `global` 扣除在录直播码率 `live_bps` 后，分配给三个通道 `[core, bt, plugin]`。
///
/// 返回的每项都是大于 0 的字节每秒上限（仅对活跃通道有意义，非活跃通道仍给一个保守上限防突发）。
/// 活跃但近乎无吞吐的通道只拿最低探测保底 [`IDLE_PROBE_BPS`]，把剩余带宽优先让给实际在跑流量的通道。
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
    let idle_threshold = IDLE_PROBE_BPS / 2;
    let probe = IDLE_PROBE_BPS
        .min(budget / active_count as u64)
        .max(MIN_FLOOR_BPS);
    let busy: [bool; 3] = std::array::from_fn(|i| active[i] && actual[i] >= idle_threshold);
    let busy_count = busy.into_iter().filter(|&b| b).count();
    let mut out = [nz(probe); 3];
    if busy_count == 0 {
        // 全部活跃通道都刚启动/尚无吞吐：均分总预算便于全速起跑
        let share = budget / active_count as u64;
        for i in 0..3 {
            out[i] = nz(if active[i] { share } else { probe });
        }
        return out;
    }
    let idle_active_count = active_count - busy_count;
    let reserved_for_idle = probe.saturating_mul(idle_active_count as u64);
    let busy_budget = budget.saturating_sub(reserved_for_idle).max(MIN_FLOOR_BPS);
    if busy_count == 1 {
        for i in 0..3 {
            out[i] = nz(if busy[i] { busy_budget } else { probe });
        }
        return out;
    }
    // 多个有实际流量的通道：保底 1/(4*busy_count)，其余按实际吞吐比例加权
    let floor = (busy_budget / (busy_count as u64 * 4)).max(MIN_FLOOR_BPS);
    let distributable = busy_budget.saturating_sub(floor * busy_count as u64);
    let total_actual: u64 = (0..3).filter(|&i| busy[i]).map(|i| actual[i]).sum();
    for i in 0..3 {
        if !busy[i] {
            out[i] = nz(probe);
            continue;
        }
        let share = if total_actual == 0 {
            distributable / busy_count as u64
        } else {
            (u128::from(distributable) * u128::from(actual[i]) / u128::from(total_actual)) as u64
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

    #[test]
    fn idle_channel_does_not_starve_busy_channel() {
        // 10 MB/s 总限速，一个活跃直链 + 一个 0 节点 BT：BT 只拿 64 KiB/s 探测保底，直链拿余下 > 9.9 MB/s
        let caps = allocate_budgets(10_000_000, 0, [true, true, false], [5_000_000, 0, 0]);
        assert_eq!(caps[1].get(), IDLE_PROBE_BPS);
        assert_eq!(caps[0].get(), 10_000_000 - IDLE_PROBE_BPS);
    }

    #[test]
    fn live_sampler_clears_stalled_streams() {
        let mgr = SpeedManager::new();
        let id = TaskId(1);
        mgr.record_live_bytes(id, 2_000_000);
        assert_eq!(mgr.sample_live_rates(1.0), 2_000_000);
        // 下一周期无增量自动清零
        assert_eq!(mgr.sample_live_rates(1.0), 0);
        mgr.clear_live_rate(id);
        assert!(!mgr.is_live_active(id));
    }
}
