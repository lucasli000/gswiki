//! [修改内容→影响范围→验证方式]
//! 在线/离线嵌入推理 QoS：离线多文本批共享计数信号量（纯 std Mutex+Condvar），
//! 在线单文本查询不经过本信号量。进程级全局状态由 OnceLock 懒初始化、随进程生命周期存在，
//! 许可通过 RAII `OfflinePermit` 对称释放，无后台线程。由本文件单测与 openai::qos_tests 验证。

use std::sync::{Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// Default offline multi-text in-flight slots when env is unset or invalid.
pub const DEFAULT_OFFLINE_EMBED_SLOTS: usize = 1;
/// Hard lower bound of offline slots.
pub const MIN_OFFLINE_EMBED_SLOTS: usize = 1;
/// Hard upper bound of offline slots.
pub const MAX_OFFLINE_EMBED_SLOTS: usize = 16;

/// Cross-thread counting semaphore for offline (multi-text) embedding batches.
///
/// Lifecycle: `offline_used` increments by 1 on permit acquisition and decrements
/// by 1 in `OfflinePermit::drop` followed by `notify_one`. No detached threads.
pub struct EmbedQos {
    offline_slots: usize,
    offline_used: Mutex<usize>,
    cv: Condvar,
}

impl EmbedQos {
    /// Create an independent semaphore instance with `slots` clamped to `1..=16`.
    pub fn new(slots: usize) -> Self {
        Self {
            offline_slots: slots.clamp(MIN_OFFLINE_EMBED_SLOTS, MAX_OFFLINE_EMBED_SLOTS),
            offline_used: Mutex::new(0),
            cv: Condvar::new(),
        }
    }

    /// Configured maximum number of concurrent offline permits.
    pub fn offline_slots(&self) -> usize {
        self.offline_slots
    }

    /// Current number of held offline permits.
    pub fn offline_in_use(&self) -> usize {
        *self
            .offline_used
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Block until an offline slot is free or `timeout` elapses.
    ///
    /// Returns `None` on timeout without consuming a slot. Callers must not hold
    /// a permit while recursively acquiring another permit on the same instance.
    pub fn acquire_offline(&self, timeout: Duration) -> Option<OfflinePermit<'_>> {
        let start = Instant::now();
        let mut used = self
            .offline_used
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if *used < self.offline_slots {
                *used += 1;
                return Some(OfflinePermit { qos: self });
            }
            let remaining = timeout.checked_sub(start.elapsed())?;
            if remaining.is_zero() {
                return None;
            }
            let (next_guard, wait) = match self.cv.wait_timeout(used, remaining) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            used = next_guard;
            if wait.timed_out() && *used >= self.offline_slots {
                return None;
            }
        }
    }
}

/// RAII permit for one offline embedding batch; releases its slot on drop.
#[derive(Debug)]
pub struct OfflinePermit<'a> {
    qos: &'a EmbedQos,
}

impl Drop for OfflinePermit<'_> {
    fn drop(&mut self) {
        {
            let mut used = self
                .qos
                .offline_used
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *used = used.saturating_sub(1);
        }
        self.qos.cv.notify_one();
    }
}

impl std::fmt::Debug for EmbedQos {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbedQos")
            .field("offline_slots", &self.offline_slots)
            .field("offline_in_use", &self.offline_in_use())
            .finish()
    }
}

/// Process-global offline embedding QoS semaphore (`GSWIKI_OFFLINE_EMBED_SLOTS`, default 1).
pub fn global_embed_qos() -> &'static EmbedQos {
    static GLOBAL: OnceLock<EmbedQos> = OnceLock::new();
    GLOBAL.get_or_init(|| {
        EmbedQos::new(parse_offline_slots(
            std::env::var("GSWIKI_OFFLINE_EMBED_SLOTS").ok().as_deref(),
        ))
    })
}

pub(crate) fn parse_offline_slots(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&slots| slots > 0)
        .unwrap_or(DEFAULT_OFFLINE_EMBED_SLOTS)
        .clamp(MIN_OFFLINE_EMBED_SLOTS, MAX_OFFLINE_EMBED_SLOTS)
}

static OFFLINE_TIMEOUT_DEGRADATIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Record a timeout-degraded offline batch that proceeded without a permit.
pub(crate) fn record_offline_timeout_degradation() {
    OFFLINE_TIMEOUT_DEGRADATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Total offline batches that timed out waiting for a permit and degraded to direct execution.
pub fn offline_qos_timeout_degradations() -> u64 {
    OFFLINE_TIMEOUT_DEGRADATIONS.load(std::sync::atomic::Ordering::Relaxed) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    #[test]
    fn offline_slots_parsing_clamps_to_valid_positive_range() {
        assert_eq!(parse_offline_slots(None), 1);
        assert_eq!(parse_offline_slots(Some("")), 1);
        assert_eq!(parse_offline_slots(Some("abc")), 1);
        assert_eq!(parse_offline_slots(Some("0")), 1);
        assert_eq!(parse_offline_slots(Some("-2")), 1);
        assert_eq!(parse_offline_slots(Some("3")), 3);
        assert_eq!(parse_offline_slots(Some(" 5 ")), 5);
        assert_eq!(parse_offline_slots(Some("64")), 16);
        assert_eq!(EmbedQos::new(0).offline_slots(), 1);
        assert_eq!(EmbedQos::new(99).offline_slots(), 16);
    }

    #[test]
    fn global_embed_qos_is_process_singleton() {
        let a = global_embed_qos();
        let b = global_embed_qos();
        assert!(std::ptr::eq(a, b));
        assert!((1..=16).contains(&a.offline_slots()));
    }

    #[test]
    fn timeout_returns_none_and_drop_notifies_waiter() {
        let qos = EmbedQos::new(1);
        let first = qos.acquire_offline(Duration::from_millis(50));
        assert!(first.is_some());
        assert_eq!(qos.offline_in_use(), 1);

        let started = Instant::now();
        let blocked = qos.acquire_offline(Duration::from_millis(30));
        assert!(blocked.is_none(), "full semaphore must time out");
        assert!(started.elapsed() >= Duration::from_millis(25));

        let got_second = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let qos_ref = &qos;
            let got_ref = Arc::clone(&got_second);
            scope.spawn(move || {
                let permit = qos_ref.acquire_offline(Duration::from_secs(2));
                if permit.is_some() {
                    got_ref.fetch_add(1, Ordering::SeqCst);
                }
                let _ = tx.send(permit.is_some());
                drop(permit);
            });
            std::thread::sleep(Duration::from_millis(80));
            assert_eq!(got_second.load(Ordering::SeqCst), 0, "permit still held");
            drop(first);
            assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap());
        });
        assert_eq!(got_second.load(Ordering::SeqCst), 1);
        assert_eq!(qos.offline_in_use(), 0);
    }

    #[test]
    fn concurrent_holders_never_exceed_slots() {
        let qos = EmbedQos::new(3);
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let barrier = Arc::new(Barrier::new(12));
        std::thread::scope(|scope| {
            for _ in 0..12 {
                let barrier = Arc::clone(&barrier);
                let active = &active;
                let peak = &peak;
                let qos = &qos;
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..4 {
                        let permit = qos.acquire_offline(Duration::from_secs(2)).unwrap();
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(2));
                        active.fetch_sub(1, Ordering::SeqCst);
                        drop(permit);
                    }
                });
            }
        });
        assert!(peak.load(Ordering::SeqCst) <= 3);
        assert_eq!(qos.offline_in_use(), 0);
    }
}
