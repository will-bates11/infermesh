use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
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
}

impl PeerMetrics {
    pub fn new() -> Self {
        Self {
            successes: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            active_requests: Arc::new(AtomicUsize::new(0)),
            avg_latency_ms: AtomicU64::new(0),
            last_success_epoch_ms: AtomicU64::new(0),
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
        self.update_avg_latency(latency_ms);

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        self.last_success_epoch_ms.store(now_ms, Ordering::Relaxed);
    }

    /// Record a failed request.
    pub fn record_failure(&self, guard: RequestGuard) {
        // Dropping guard decrements active_requests.
        drop(guard);
        self.failures.fetch_add(1, Ordering::Relaxed);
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
}
