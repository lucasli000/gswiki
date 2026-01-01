//! Per-principal budget for expensive operations.
//!
//! The local owner is trusted and runs the UI; a remote token can enqueue jobs,
//! trigger LLM runs and rebuild vectors. Without a budget one leaked token can
//! occupy the single writer for hours. This is a sliding window over operation
//! starts, not a rate limit on ordinary reads/searches.

use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

pub struct OperationBudget {
    limit: usize,
    window: Duration,
    hits: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl OperationBudget {
    pub fn new(limit: usize, window: Duration) -> Self {
        Self {
            limit,
            window,
            hits: Mutex::new(HashMap::new()),
        }
    }

    /// Remote budget from the environment. The local owner is never limited here.
    pub fn from_env() -> Self {
        let limit = std::env::var("GSWIKI_REMOTE_OPS_PER_MINUTE")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(30);
        Self::new(limit, Duration::from_secs(60))
    }

    pub fn remote_limit(&self) -> usize {
        self.limit
    }

    /// Record an operation start. `Err(retry_after)` means the principal is over budget.
    pub fn check(&self, key: &str, local: bool) -> Result<(), Duration> {
        if local || self.limit == 0 {
            return Ok(());
        }
        let now = Instant::now();
        let mut hits = self
            .hits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let outcome = {
            let queue = hits.entry(key.to_owned()).or_default();
            while let Some(start) = queue.front() {
                if now.duration_since(*start) > self.window {
                    queue.pop_front();
                } else {
                    break;
                }
            }
            if queue.len() >= self.limit {
                let oldest = queue.front().copied().unwrap_or(now);
                let retry = self.window.saturating_sub(now.duration_since(oldest));
                Err(retry.max(Duration::from_secs(1)))
            } else {
                queue.push_back(now);
                Ok(())
            }
        };
        // A token that was revoked long ago would otherwise keep its map entry forever.
        // Periodically drop principals whose whole window has expired; the cap keeps the
        // sweep rare and the map bounded by active principals.
        if hits.len() > 1024 {
            hits.retain(|_, queue| {
                queue
                    .back()
                    .map(|start| now.duration_since(*start) <= self.window)
                    .unwrap_or(false)
            });
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_principals_get_a_sliding_window_budget() {
        let budget = OperationBudget::new(2, Duration::from_secs(60));
        assert!(budget.check("token-a", false).is_ok());
        assert!(budget.check("token-a", false).is_ok());
        let retry = budget.check("token-a", false).unwrap_err();
        assert!(retry >= Duration::from_secs(1) && retry <= Duration::from_secs(60));
        // A different principal has its own window.
        assert!(budget.check("token-b", false).is_ok());
    }

    #[test]
    fn the_local_owner_is_not_limited_by_the_remote_budget() {
        let budget = OperationBudget::new(1, Duration::from_secs(60));
        for _ in 0..50 {
            assert!(budget.check("local", true).is_ok());
        }
    }

    #[test]
    fn a_zero_limit_disables_the_budget() {
        let budget = OperationBudget::new(0, Duration::from_secs(60));
        for _ in 0..50 {
            assert!(budget.check("token-a", false).is_ok());
        }
    }
}
