use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

/// Per-peer routing metrics, updated atomically after each request.
pub struct PeerMetrics {
    /// Total successful requests routed to this peer.
    pub successes: AtomicU64,
    /// Total failed requests (connection error, timeout, etc.).
    pub failures: AtomicU64,
    /// Number of requests currently in-flight to this peer.
    pub active_requests: AtomicUsize,
    /// Rolling average latency in milliseconds (exponential moving average).
    /// Stored as integer milliseconds for atomic access.
    pub avg_latency_ms: AtomicU64,
    /// Timestamp of last successful request (epoch millis).
    pub last_success_epoch_ms: AtomicU64,
}

impl PeerMetrics {
    pub fn new() -> Self {
        Self {
            successes: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            active_requests: AtomicUsize::new(0),
            avg_latency_ms: AtomicU64::new(0),
            last_success_epoch_ms: AtomicU64::new(0),
        }
    }

    /// Record the start of a request. Returns a guard that should be
    /// passed to `record_success` or `record_failure`.
    pub fn start_request(&self) -> RequestGuard {
        self.active_requests.fetch_add(1, Ordering::Relaxed);
        RequestGuard {
            start: Instant::now(),
        }
    }

    /// Record a successful request completion.
    pub fn record_success(&self, guard: RequestGuard) {
        self.active_requests.fetch_sub(1, Ordering::Relaxed);
        self.successes.fetch_add(1, Ordering::Relaxed);

        let latency_ms = guard.start.elapsed().as_millis() as u64;
        self.update_avg_latency(latency_ms);

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        self.last_success_epoch_ms.store(now_ms, Ordering::Relaxed);
    }

    /// Record a failed request.
    pub fn record_failure(&self, _guard: RequestGuard) {
        self.active_requests.fetch_sub(1, Ordering::Relaxed);
        self.failures.fetch_add(1, Ordering::Relaxed);
    }

    /// Exponential moving average: new_avg = 0.7 * old_avg + 0.3 * sample
    fn update_avg_latency(&self, sample_ms: u64) {
        let old = self.avg_latency_ms.load(Ordering::Relaxed);
        let new = if old == 0 {
            sample_ms
        } else {
            (old * 7 + sample_ms * 3) / 10
        };
        self.avg_latency_ms.store(new, Ordering::Relaxed);
    }

    /// Compute a routing score (lower = better).
    ///
    /// Score formula:
    ///   score = latency_ms + (active_requests * 200) + (failure_penalty)
    ///
    /// failure_penalty = if total > 0 { (failures / total) * 1000 } else { 0 }
    ///
    /// A peer with 50ms avg latency, 0 active, 0 failures scores 50.
    /// A peer with 50ms avg latency, 2 active, 0 failures scores 450.
    /// A peer with 50ms avg latency, 0 active, 50% failure rate scores 550.
    pub fn score(&self) -> u64 {
        let latency = self.avg_latency_ms.load(Ordering::Relaxed);
        let active = self.active_requests.load(Ordering::Relaxed) as u64;
        let successes = self.successes.load(Ordering::Relaxed);
        let failures = self.failures.load(Ordering::Relaxed);
        let total = successes + failures;

        let failure_penalty = if total > 0 {
            (failures * 1000) / total
        } else {
            0
        };

        latency + (active * 200) + failure_penalty
    }

    /// Get a snapshot of metrics for status display.
    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            successes: self.successes.load(Ordering::Relaxed),
            failures: self.failures.load(Ordering::Relaxed),
            active_requests: self.active_requests.load(Ordering::Relaxed),
            avg_latency_ms: self.avg_latency_ms.load(Ordering::Relaxed),
        }
    }
}

impl Default for PeerMetrics {
    fn default() -> Self {
        Self::new()
    }
}

/// Tracks the start time of an in-flight request.
pub struct RequestGuard {
    pub start: Instant,
}

/// Serializable snapshot of peer metrics for status endpoint.
#[derive(Clone, serde::Serialize)]
pub struct MetricsSnapshot {
    pub successes: u64,
    pub failures: u64,
    pub active_requests: usize,
    pub avg_latency_ms: u64,
}
