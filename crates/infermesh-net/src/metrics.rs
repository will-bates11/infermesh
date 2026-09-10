use infermesh_core::capability::PeerResources;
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

    /// Whether this peer has ever completed a request, either way.
    ///
    /// A peer that has not is unranked rather than excellent: every term in
    /// the score is derived from completed requests, so a freshly connected
    /// peer scores 0, the best value possible, and outranks every peer that
    /// has actually proved itself. Callers ranking a candidate set use this
    /// to substitute a neutral score instead (see [`neutral_score`]).
    pub fn has_samples(&self) -> bool {
        self.successes.load(Ordering::Relaxed) + self.failures.load(Ordering::Relaxed) > 0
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

/// The score to rank a peer at when it has no measurements of its own: the
/// median of the peers that do.
///
/// Ranking an unmeasured peer at 0 makes it beat every peer that has actually
/// served something, so the next request after any peer joins goes to the peer
/// we know least about, whatever hardware it is on. Ranking it at the worst
/// score is the opposite mistake: it would never be chosen, so it would never
/// gain a measurement, and a healthy new peer would stay frozen out for the
/// life of the connection. The median puts it mid-pack, where it beats the
/// worse half and so gets sampled quickly, without displacing peers already
/// known to be good.
///
/// Sorts `measured` in place. With an even count it takes the midpoint of the
/// two middle values rather than either one: with a set as small as one healthy
/// peer and one failing peer, picking a side would either tie the unknown peer
/// with the failing one or hand it the healthy one's rank, and both of those
/// are the mistakes above in miniature. Returns 0 for an empty slice, where
/// every candidate is unmeasured, all of them tie, and the caller's shuffle
/// decides the order.
pub fn neutral_score(measured: &mut [u64]) -> u64 {
    if measured.is_empty() {
        return 0;
    }
    measured.sort_unstable();
    let mid = measured.len() / 2;
    if measured.len() % 2 == 1 {
        return measured[mid];
    }
    // Midpoint written as low + half the gap: (low + high) / 2 would overflow
    // on scores near u64::MAX, which a peer with a large failure penalty and a
    // tuned weight can reach.
    let (low, high) = (measured[mid - 1], measured[mid]);
    low + (high - low) / 2
}

/// Score every peer in a candidate set, ranking those with no measurements at
/// [`neutral_score`] instead of at the 0 their empty counters would produce.
///
/// Done over the whole set rather than per peer because the neutral value is a
/// property of the set: it is the median of whatever the measured peers scored.
pub fn effective_scores(peers: &[Arc<PeerMetrics>], w: &ScoreWeights) -> Vec<u64> {
    let mut measured: Vec<u64> = peers
        .iter()
        .filter(|m| m.has_samples())
        .map(|m| m.score_with_weights(w))
        .collect();
    let neutral = neutral_score(&mut measured);
    peers
        .iter()
        .map(|m| {
            if m.has_samples() {
                m.score_with_weights(w)
            } else {
                neutral
            }
        })
        .collect()
}

/// What a peer's currently loaded models say about its fitness to serve
/// `model`, as a penalty added to its measured score.
///
/// Zero when the peer advertises no resources at all. That is the case for any
/// peer predating the field and for any backend with no notion of residency,
/// and it has to read as "no information" rather than as bad news: penalizing
/// silence would route around every OpenAI-compatible peer in the mesh.
///
/// Added on top of the measured score rather than replacing part of it, and it
/// applies to unmeasured peers too. That is the point: residency is known from
/// the advertisement before a peer has served anything, so a cold CPU-only peer
/// that just connected no longer looks identical to a warm one with a GPU.
pub fn residency_penalty(resources: Option<&PeerResources>, model: &str, w: &ScoreWeights) -> u64 {
    let Some(resources) = resources else {
        return 0;
    };
    let mut penalty = 0u64;
    if !resources.is_resident(model) {
        penalty = penalty.saturating_add(w.cold_model_penalty_ms);
    }
    if resources.accelerator() == Some(false) {
        penalty = penalty.saturating_add(w.cpu_only_penalty_ms);
    }
    penalty
}

/// Weights used by `score_with_weights`. Defaults reproduce the historical
/// scoring formula so untuned deployments behave the same as before.
#[derive(Debug, Clone)]
pub struct ScoreWeights {
    pub active_request_penalty_ms: u64,
    pub lifetime_failure_weight: u64,
    pub recent_failure_penalty_ms: u64,
    /// Added when a peer reports its resident models and the requested one is
    /// not among them, so serving it means loading from disk first.
    pub cold_model_penalty_ms: u64,
    /// Added when a peer reports resident models and none of them have any
    /// bytes on an accelerator.
    pub cpu_only_penalty_ms: u64,
}

impl Default for ScoreWeights {
    fn default() -> Self {
        Self {
            active_request_penalty_ms: 200,
            lifetime_failure_weight: 1000,
            recent_failure_penalty_ms: 500,
            // Both are priors, not measurements: they matter most before the
            // latency EMA has seen the peer, and are outweighed by it once it
            // has. Sized against what they stand for. Loading a multi-gigabyte
            // model off disk costs seconds, so a cold peer is discounted by
            // about one such load. CPU generation is commonly several times
            // slower than GPU, but the penalty is deliberately smaller than
            // that gap: it only has to break a tie until real latency data
            // arrives, and over-penalizing would strand a CPU-only peer that
            // is the mesh's only holder of a model. Set either to 0 to
            // restore the pre-residency ordering.
            cold_model_penalty_ms: 5_000,
            cpu_only_penalty_ms: 2_000,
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
            // Residency terms are applied by the router, which knows the peer
            // and the requested model; they are not part of this score.
            ..ScoreWeights::default()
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

    /// A peer that has completed a request at `latency_ms`.
    fn measured(latency_ms: u64) -> Arc<PeerMetrics> {
        let m = PeerMetrics::new();
        let g = m.start_request();
        m.record_success(g);
        // record_success stores a real elapsed time; overwrite it so the test
        // controls the value rather than the clock.
        m.avg_latency_ms.store(latency_ms, Ordering::Relaxed);
        Arc::new(m)
    }

    /// A peer that has just connected and never completed a request.
    fn unmeasured() -> Arc<PeerMetrics> {
        Arc::new(PeerMetrics::new())
    }

    #[test]
    fn has_samples_is_false_until_a_request_completes() {
        let m = PeerMetrics::new();
        assert!(!m.has_samples(), "a fresh peer has no samples");

        let g = m.start_request();
        assert!(
            !m.has_samples(),
            "an in-flight request is not yet a sample: it has not completed"
        );
        m.record_success(g);
        assert!(m.has_samples());

        // A peer that only ever fails is still measured, and its failure
        // penalties must apply rather than being replaced by the neutral score.
        let f = PeerMetrics::new();
        let g = f.start_request();
        f.record_failure(g);
        assert!(f.has_samples());
    }

    #[test]
    fn neutral_score_takes_the_median_of_measured_peers() {
        assert_eq!(
            neutral_score(&mut []),
            0,
            "no measured peers: everything ties"
        );
        assert_eq!(neutral_score(&mut [70]), 70);
        // Even count takes the midpoint of the two middle values.
        assert_eq!(neutral_score(&mut [10, 90]), 50);
        assert_eq!(neutral_score(&mut [10, 50, 90]), 50);
        // Order of the input must not matter.
        assert_eq!(neutral_score(&mut [90, 10, 50]), 50);
        assert_eq!(neutral_score(&mut [10, 20, 80, 90]), 50);
        // The midpoint must not overflow on scores near the top of the range.
        assert_eq!(
            neutral_score(&mut [u64::MAX - 2, u64::MAX]),
            u64::MAX - 1,
            "(low + high) / 2 would wrap here"
        );
    }

    /// The bug this replaced: every score term is derived from completed
    /// requests, so a peer that has completed none scored 0, the best value
    /// possible, and displaced peers already known to be healthy.
    #[test]
    fn an_unmeasured_peer_does_not_outrank_a_healthy_measured_peer() {
        let w = ScoreWeights::default();
        let peers = vec![measured(40), unmeasured(), measured(60)];

        let scores = effective_scores(&peers, &w);

        assert_eq!(scores[0], 40);
        assert_eq!(scores[2], 60);
        assert_eq!(
            scores[1], 50,
            "the unmeasured peer ranks at the median of the measured ones"
        );
        assert!(
            scores[1] >= scores[0],
            "an unmeasured peer must not beat the best measured peer"
        );
    }

    /// The opposite failure mode: ranking an unmeasured peer worst would mean
    /// it is never chosen, so it never gains a measurement, so it stays frozen
    /// out for the life of the connection.
    #[test]
    fn an_unmeasured_peer_still_beats_the_worst_measured_peer() {
        let w = ScoreWeights::default();
        let peers = vec![measured(10), measured(20), measured(9_000), unmeasured()];

        let scores = effective_scores(&peers, &w);

        assert!(
            scores[3] < scores[2],
            "unmeasured ({}) must rank ahead of a peer known to be slow ({}), \
             or it can never earn a sample",
            scores[3],
            scores[2]
        );
    }

    #[test]
    fn all_peers_unmeasured_ties_so_the_callers_shuffle_decides() {
        let w = ScoreWeights::default();
        let peers = vec![unmeasured(), unmeasured(), unmeasured()];
        assert_eq!(effective_scores(&peers, &w), vec![0, 0, 0]);
    }

    fn resources(models: &[(&str, Option<u64>)]) -> PeerResources {
        PeerResources {
            loaded: models
                .iter()
                .map(|(name, vram)| infermesh_core::capability::LoadedModel {
                    name: (*name).to_string(),
                    size_bytes: Some(4_000),
                    vram_bytes: *vram,
                })
                .collect(),
        }
    }

    #[test]
    fn a_peer_that_reports_nothing_is_never_penalized() {
        let w = ScoreWeights::default();
        assert_eq!(
            residency_penalty(None, "llama3.2", &w),
            0,
            "an older peer or an OpenAI-compatible backend reports no residency; \
             silence must not be read as bad news"
        );
    }

    #[test]
    fn a_cold_peer_is_penalized_and_a_warm_one_is_not() {
        let w = ScoreWeights::default();
        let warm = resources(&[("llama3.2:latest", Some(4_000))]);
        let cold = resources(&[("mistral:latest", Some(4_000))]);

        assert_eq!(residency_penalty(Some(&warm), "llama3.2", &w), 0);
        assert_eq!(
            residency_penalty(Some(&cold), "llama3.2", &w),
            w.cold_model_penalty_ms
        );
    }

    #[test]
    fn a_cpu_only_peer_is_penalized_and_an_idle_one_is_not() {
        let w = ScoreWeights::default();
        let cpu = resources(&[("llama3.2:latest", Some(0))]);
        let gpu = resources(&[("llama3.2:latest", Some(4_000))]);
        let idle = resources(&[]);

        assert_eq!(
            residency_penalty(Some(&cpu), "llama3.2", &w),
            w.cpu_only_penalty_ms,
            "resident on the CPU: warm, but slow"
        );
        assert_eq!(residency_penalty(Some(&gpu), "llama3.2", &w), 0);
        assert_eq!(
            residency_penalty(Some(&idle), "llama3.2", &w),
            w.cold_model_penalty_ms,
            "an idle node is cold, but nothing loaded says nothing about whether \
             it has an accelerator, so it is not charged the CPU penalty"
        );
    }

    /// The scenario from the issue: a cold CPU-only peer that just connected
    /// must not outrank a warm GPU peer that has been serving requests.
    #[test]
    fn a_warm_gpu_peer_outranks_a_freshly_connected_cold_cpu_peer() {
        let w = ScoreWeights::default();
        let warm_gpu = measured(800);
        let cold_cpu = unmeasured();

        let scores = effective_scores(&[Arc::clone(&warm_gpu), Arc::clone(&cold_cpu)], &w);
        let warm_total = scores[0]
            + residency_penalty(
                Some(&resources(&[("llama3.2:latest", Some(4_000))])),
                "llama3.2",
                &w,
            );
        let cold_total = scores[1]
            + residency_penalty(
                Some(&resources(&[("mistral:latest", Some(0))])),
                "llama3.2",
                &w,
            );

        assert!(
            warm_total < cold_total,
            "warm GPU peer scored {warm_total}, cold CPU peer {cold_total}"
        );
    }

    #[test]
    fn zeroed_weights_restore_the_pre_residency_ordering() {
        let w = ScoreWeights {
            cold_model_penalty_ms: 0,
            cpu_only_penalty_ms: 0,
            ..ScoreWeights::default()
        };
        let cold_cpu = resources(&[("mistral:latest", Some(0))]);
        assert_eq!(residency_penalty(Some(&cold_cpu), "llama3.2", &w), 0);
    }

    #[test]
    fn a_currently_broken_peer_keeps_its_penalty_rather_than_the_neutral_score() {
        let w = ScoreWeights::default();
        let broken = PeerMetrics::new();
        for _ in 0..3 {
            let g = broken.start_request();
            broken.record_failure(g);
        }
        let broken = Arc::new(broken);
        let peers = vec![measured(50), Arc::clone(&broken), unmeasured()];

        let scores = effective_scores(&peers, &w);

        assert_eq!(scores[1], broken.score_with_weights(&w));
        assert!(
            scores[1] > scores[2],
            "a peer failing every request must rank worse than an unknown one"
        );
    }
}
