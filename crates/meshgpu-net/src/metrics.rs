use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

/// Per-peer routing metrics, updated atomically after each request.
pub struct PeerMetrics {
    /// Total successful requests routed to this peer.
    pub successes: AtomicU64,
    /// Total failed requests (connection error, timeout, etc.).
    pub failures: AtomicU64,
    /// Number of requests currently in-flight to this peer.
    pub active_requests: Arc<AtomicUsize>,
    /// Rolling average latency in milliseconds (exponential moving average).
    /// Stored as integer milliseconds for atomic access.
    pub avg_latency_ms: AtomicU64,
    /// Timestamp of last successful request (epoch millis).
    pub last_success_epoch_ms: AtomicU64,
    /// Consecutive failures since the last success. Used by the scorer to
    /// quickly deprioritize a peer that is currently broken without waiting
    /// for the lifetime failure ratio to move.
    pub consecutive_failures: AtomicU64,
}

impl PeerMetrics {
    pub fn new() -> Self {
        Self {
            successes: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            active_requests: Arc::new(AtomicUsize::new(0)),
            avg_latency_ms: AtomicU64::new(0),
            last_success_epoch_ms: AtomicU64::new(0),
            consecutive_failures: AtomicU64::new(0),
        }
    }

    /// Record the start of a request. Returns a guard that decrements
    /// active_requests on drop, even if the future is cancelled.
    pub fn start_request(&self) -> RequestGuard {
        self.active_requests.fetch_add(1, Ordering::Relaxed);
        RequestGuard {
            start: Instant::now(),
            counter: Arc::clone(&self.active_requests),
        }
    }

    /// Record a successful request completion.
    pub fn record_success(&self, guard: RequestGuard) {
        let latency_ms = guard.start.elapsed().as_millis() as u64;
        // Dropping guard decrements active_requests.
        drop(guard);
        self.successes.fetch_add(1, Ordering::Relaxed);
        self.consecutive_failures.store(0, Ordering::Relaxed);
        self.update_avg_latency(latency_ms);

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.last_success_epoch_ms.store(now_ms, Ordering::Relaxed);
    }

    /// Record a failed request.
    pub fn record_failure(&self, guard: RequestGuard) {
        // Dropping guard decrements active_requests.
        drop(guard);
        self.failures.fetch_add(1, Ordering::Relaxed);
        self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// Exponential moving average: new_avg = 0.7 * old_avg + 0.3 * sample
    /// Uses a CAS loop to avoid lost-update races.
    fn update_avg_latency(&self, sample_ms: u64) {
        let mut old = self.avg_latency_ms.load(Ordering::Relaxed);
        loop {
            let new = if old == 0 {
                sample_ms
            } else {
                (old * 7 + sample_ms * 3) / 10
            };
            match self.avg_latency_ms.compare_exchange_weak(
                old,
                new,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => old = actual,
            }
        }
    }

    /// Compute a routing score (lower = better).
    ///
    /// Score formula:
    ///   score = latency_ms
    ///         + (active_requests * active_request_penalty_ms)
    ///         + lifetime_failure_penalty
    ///         + (consecutive_failures * recent_failure_penalty_ms)
    ///
    /// lifetime_failure_penalty = if total > 0 { (failures / total) * 1000 } else { 0 }
    ///
    /// The consecutive-failure term decays back to zero on the next success,
    /// so a peer that is currently broken is deprioritized quickly without
    /// waiting for its lifetime failure ratio to move.
    pub fn score(&self) -> u64 {
        self.score_with_weights(&ScoreWeights::default())
    }

    /// Same as `score` but with caller-provided weights, used when the
    /// operator has tuned routing in `[mesh]` config.
    pub fn score_with_weights(&self, w: &ScoreWeights) -> u64 {
        let latency = self.avg_latency_ms.load(Ordering::Relaxed);
        let active = self.active_requests.load(Ordering::Relaxed) as u64;
        let successes = self.successes.load(Ordering::Relaxed);
        let failures = self.failures.load(Ordering::Relaxed);
        let consecutive = self.consecutive_failures.load(Ordering::Relaxed);
        let total = successes + failures;

        let lifetime_penalty = (failures * w.lifetime_failure_weight)
            .checked_div(total)
            .unwrap_or(0);
        let recent_penalty = consecutive * w.recent_failure_penalty_ms;

        latency + (active * w.active_request_penalty_ms) + lifetime_penalty + recent_penalty
    }

    /// Get a snapshot of metrics for status display.
    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            successes: self.successes.load(Ordering::Relaxed),
            failures: self.failures.load(Ordering::Relaxed),
            active_requests: self.active_requests.load(Ordering::Relaxed),
            avg_latency_ms: self.avg_latency_ms.load(Ordering::Relaxed),
            consecutive_failures: self.consecutive_failures.load(Ordering::Relaxed),
        }
    }
}

/// Weights used by `score_with_weights`. Defaults reproduce the historical
/// scoring formula so untuned deployments behave the same as before.
#[derive(Debug, Clone)]
pub struct ScoreWeights {
    pub active_request_penalty_ms: u64,
    pub lifetime_failure_weight: u64,
    pub recent_failure_penalty_ms: u64,
}

impl Default for ScoreWeights {
    fn default() -> Self {
        Self {
            active_request_penalty_ms: 200,
            lifetime_failure_weight: 1000,
            recent_failure_penalty_ms: 500,
        }
    }
}

impl Default for PeerMetrics {
    fn default() -> Self {
        Self::new()
    }
}

/// Tracks the start time of an in-flight request.
/// Decrements active_requests on drop so cancellation never leaks the counter.
pub struct RequestGuard {
    pub start: Instant,
    counter: Arc<AtomicUsize>,
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Serializable snapshot of peer metrics for status endpoint.
#[derive(Clone, serde::Serialize)]
pub struct MetricsSnapshot {
    pub successes: u64,
    pub failures: u64,
    pub active_requests: usize,
    pub avg_latency_ms: u64,
    /// Failures since the last success; reset on the next success. Useful
    /// for spotting peers that were healthy historically but are currently
    /// broken.
    pub consecutive_failures: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ema_first_sample() {
        let m = PeerMetrics::new();
        m.update_avg_latency(100);
        assert_eq!(m.avg_latency_ms.load(Ordering::Relaxed), 100);
    }

    #[test]
    fn ema_second_sample_formula() {
        let m = PeerMetrics::new();
        m.update_avg_latency(100);
        m.update_avg_latency(200);
        // (100*7 + 200*3) / 10 = 130
        assert_eq!(m.avg_latency_ms.load(Ordering::Relaxed), 130);
    }

    #[test]
    fn ema_same_value_stays_same() {
        let m = PeerMetrics::new();
        m.update_avg_latency(50);
        m.update_avg_latency(50);
        assert_eq!(m.avg_latency_ms.load(Ordering::Relaxed), 50);
    }

    #[test]
    fn score_zero_on_new_peer() {
        let m = PeerMetrics::new();
        assert_eq!(m.score(), 0);
    }

    #[test]
    fn score_latency_only() {
        let m = PeerMetrics::new();
        m.update_avg_latency(50);
        assert_eq!(m.score(), 50);
    }

    #[test]
    fn score_active_requests_penalty() {
        let m = PeerMetrics::new();
        m.update_avg_latency(50);
        m.active_requests.fetch_add(2, Ordering::Relaxed);
        // 50 + 2*200 = 450
        assert_eq!(m.score(), 450);
        m.active_requests.fetch_sub(2, Ordering::Relaxed);
    }

    #[test]
    fn score_fifty_percent_failure_penalty() {
        let m = PeerMetrics::new();
        m.update_avg_latency(50);
        m.successes.store(1, Ordering::Relaxed);
        m.failures.store(1, Ordering::Relaxed);
        // 50 + 0 + (1*1000/2) = 50 + 500 = 550
        assert_eq!(m.score(), 550);
    }

    #[test]
    fn score_zero_total_no_penalty() {
        let m = PeerMetrics::new();
        // No requests yet, failure_penalty = 0
        assert_eq!(m.score(), 0);
    }

    #[test]
    fn start_request_increments_active() {
        let m = PeerMetrics::new();
        let guard = m.start_request();
        assert_eq!(m.active_requests.load(Ordering::Relaxed), 1);
        drop(guard);
        assert_eq!(m.active_requests.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn record_success_updates_counters() {
        let m = PeerMetrics::new();
        let guard = m.start_request();
        m.record_success(guard);
        assert_eq!(m.successes.load(Ordering::Relaxed), 1);
        assert_eq!(m.failures.load(Ordering::Relaxed), 0);
        assert_eq!(m.active_requests.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn record_failure_updates_counters() {
        let m = PeerMetrics::new();
        let guard = m.start_request();
        m.record_failure(guard);
        assert_eq!(m.failures.load(Ordering::Relaxed), 1);
        assert_eq!(m.successes.load(Ordering::Relaxed), 0);
        assert_eq!(m.active_requests.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn consecutive_failures_increment_and_reset() {
        let m = PeerMetrics::new();
        for _ in 0..3 {
            let g = m.start_request();
            m.record_failure(g);
        }
        assert_eq!(m.consecutive_failures.load(Ordering::Relaxed), 3);

        let g = m.start_request();
        m.record_success(g);
        assert_eq!(m.consecutive_failures.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn score_consecutive_failure_penalty() {
        let m = PeerMetrics::new();
        m.update_avg_latency(50);
        for _ in 0..2 {
            let g = m.start_request();
            m.record_failure(g);
        }
        // 2 consecutive failures, default recent_failure_penalty_ms = 500
        // Plus lifetime: 2/2 * 1000 = 1000
        // Plus latency: 50
        // Total: 50 + 0 + 1000 + 1000 = 2050
        assert_eq!(m.score(), 2050);
    }

    #[test]
    fn score_with_custom_weights() {
        let m = PeerMetrics::new();
        m.update_avg_latency(50);
        let g = m.start_request();
        m.record_failure(g);
        let weights = ScoreWeights {
            active_request_penalty_ms: 0,
            lifetime_failure_weight: 0,
            recent_failure_penalty_ms: 100,
        };
        // 50 + 0 + 0 + 1*100 = 150
        assert_eq!(m.score_with_weights(&weights), 150);
    }

    #[test]
    fn snapshot_includes_consecutive_failures() {
        let m = PeerMetrics::new();
        let g = m.start_request();
        m.record_failure(g);
        let s = m.snapshot();
        assert_eq!(s.consecutive_failures, 1);
    }
}
