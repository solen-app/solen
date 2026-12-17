//! 动态下载限速器：按字节每秒限制经中转读出的下行流量，供插件 `download` 等由宿主限速的场景共用。

use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

/// 单次等待上限：限速突然调得很低时仍定期推进，避免上游服务器断开空闲连接。
const MAX_WAIT: Duration = Duration::from_secs(30);

/// 令牌桶限速器：多个连接共享同一速率上限，运行中可随时通过 [`SpeedLimit::set`] 调整。
pub struct SpeedLimit {
    /// 上限，字节每秒；0 表示不限。
    rate: AtomicU64,
    /// 累计已通过的字节数，供外部计算实际吞吐。
    transferred: AtomicU64,
    /// 下一次允许立即通过的时刻。
    next: Mutex<Instant>,
    /// 速率放宽或取消时唤醒正在等待的连接。
    changed: Notify,
}

impl SpeedLimit {
    /// 创建限速器；`rate` 为 `None` 时不限速。
    pub fn new(rate: Option<NonZeroU64>) -> Arc<Self> {
        Arc::new(Self {
            rate: AtomicU64::new(rate.map_or(0, NonZeroU64::get)),
            transferred: AtomicU64::new(0),
            next: Mutex::new(Instant::now()),
            changed: Notify::new(),
        })
    }

    /// 当前速率上限（字节每秒）；`None` 表示不限。
    pub fn get(&self) -> Option<NonZeroU64> {
        NonZeroU64::new(self.rate.load(Ordering::Relaxed))
    }

    /// 调整速率上限（字节每秒）；`None` 表示取消限速。
    ///
    /// 取消限速时立即放行全部等待者；上调限速时按 `old_rate / new_rate` 等比折算未消化欠账而不清零，
    /// 避免多通道动态调速时免除欠账造成超限。
    pub fn set(&self, rate: Option<NonZeroU64>) {
        let new_rate = rate.map_or(0, NonZeroU64::get);
        let old_rate = self.rate.swap(new_rate, Ordering::Relaxed);
        if new_rate == 0 {
            let mut next = self.next.lock().expect("SpeedLimit 锁不会中毒");
            *next = Instant::now();
            drop(next);
            self.changed.notify_waiters();
        } else if old_rate != 0 && new_rate > old_rate {
            let mut next = self.next.lock().expect("SpeedLimit 锁不会中毒");
            let now = Instant::now();
            if *next > now {
                let debt = (*next).saturating_duration_since(now);
                let scaled_nanos = (debt.as_nanos() * u128::from(old_rate)) / u128::from(new_rate);
                let scaled = Duration::from_nanos(scaled_nanos.min(u128::from(u64::MAX)) as u64);
                *next = now + scaled;
            }
            drop(next);
            self.changed.notify_waiters();
        }
    }

    /// 累计经此限速器放行的字节数。
    pub fn transferred(&self) -> u64 {
        self.transferred.load(Ordering::Relaxed)
    }

    /// 对已经从网络读到的缓冲区同时执行全局与单任务限速，按当前限速切分大块以便及时响应调整。
    pub async fn throttle(&self, task: &Self, mut bytes: usize) {
        while bytes > 0 {
            let n = bytes.min(self.chunk_size()).min(task.chunk_size());
            self.admit(n).await;
            task.admit(n).await;
            bytes -= n;
        }
    }

    /// 建议的单次读取块大小（字节），避免极低限速下一次读大块造成突发尖刺。
    pub(crate) fn chunk_size(&self) -> usize {
        let rate = self.rate.load(Ordering::Relaxed);
        if rate == 0 {
            16 * 1024
        } else {
            (rate / 8).clamp(1024, 16 * 1024) as usize
        }
    }

    /// 申请放行 `bytes` 字节；超过速率上限时异步等待。
    pub(crate) async fn admit(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        self.transferred.fetch_add(bytes as u64, Ordering::Relaxed);
        // 在读取 rate 与计算等待前先注册并 enable Notify，避免与 SpeedLimit::set 的 notify_waiters 产生丢失唤醒竞态
        let mut notified = Box::pin(self.changed.notified());
        notified.as_mut().enable();
        let mut prev_rate = self.rate.load(Ordering::Relaxed);
        if prev_rate == 0 {
            return;
        }
        let need_nanos = (u128::from(bytes as u64) * 1_000_000_000) / u128::from(prev_rate);
        let need = Duration::from_nanos(need_nanos.min(u128::from(u64::MAX)) as u64).min(MAX_WAIT);
        let mut deadline = {
            let mut next = self.next.lock().expect("SpeedLimit 锁不会中毒");
            let now = Instant::now();
            let start = (*next).max(now);
            let wait = start.saturating_duration_since(now).min(MAX_WAIT);
            *next = (start + need).min(now + MAX_WAIT);
            if wait.is_zero() {
                return;
            }
            now + wait
        };
        loop {
            let now = Instant::now();
            let Some(wait) = deadline.checked_duration_since(now) else {
                return;
            };
            if wait.is_zero() {
                return;
            }
            tokio::select! {
                () = tokio::time::sleep(wait) => return,
                () = notified.as_mut() => {
                    // 下次检查前先重新注册 Notify，防止连续调速丢失唤醒
                    notified = Box::pin(self.changed.notified());
                    notified.as_mut().enable();
                    let cur_rate = self.rate.load(Ordering::Relaxed);
                    if cur_rate == 0 {
                        return;
                    }
                    let woke = Instant::now();
                    if cur_rate > prev_rate {
                        let left = deadline.saturating_duration_since(woke);
                        let scaled_nanos =
                            (left.as_nanos() * u128::from(prev_rate)) / u128::from(cur_rate);
                        let scaled = Duration::from_nanos(
                            scaled_nanos.min(u128::from(u64::MAX)) as u64,
                        );
                        deadline = woke + scaled;
                        prev_rate = cur_rate;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn relaxing_speed_limit_wakes_blocked_admit_promptly() {
        let limit = SpeedLimit::new(NonZeroU64::new(100));
        // 第一次申请消耗 1000B，使下一次 admit 预计需要等待 10s
        limit.admit(1000).await;
        let waiting = Arc::clone(&limit);
        let handle = tokio::spawn(async move {
            waiting.admit(100).await;
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let started = Instant::now();
        limit.set(None);
        tokio::time::timeout(Duration::from_millis(500), handle)
            .await
            .expect("取消限速后应立即唤醒等待者")
            .expect("任务不应 panic");
        assert!(started.elapsed() < Duration::from_millis(300));
    }

    #[tokio::test]
    async fn raising_speed_limit_scales_debt_instead_of_clearing_it() {
        let limit = SpeedLimit::new(NonZeroU64::new(1000));
        // 1000B/s 下申请 400B -> 下一请求需等 400ms
        limit.admit(400).await;
        let waiting = Arc::clone(&limit);
        let started = Instant::now();
        let handle = tokio::spawn(async move {
            waiting.admit(100).await;
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        // 上调到 2000B/s：剩余约 360ms 折算为约 180ms，不应瞬间放行也不应等满 400ms
        limit.set(NonZeroU64::new(2000));
        tokio::time::timeout(Duration::from_millis(350), handle)
            .await
            .expect("提速后应在折算时间内放行")
            .expect("任务不应 panic");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(140),
            "提速不应清零欠账瞬间放行，实际耗时 {elapsed:?}"
        );
    }
}
