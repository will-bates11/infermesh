//! Mesh-side Prometheus metrics. Registered against the global default
//! registry so they appear in any process that calls `prometheus::gather()`,
//! including the cli's `/metrics` endpoint.

use prometheus::{HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGaugeVec, Opts};
use std::sync::LazyLock;

/// Number of relay requests served, labeled by method ("chat", "generate",
/// "embed") and outcome ("success" or "failure").
pub static RELAY_REQUESTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    prometheus::register_int_counter_vec!(
        Opts::new(
            "infermesh_mesh_relay_requests_total",
            "Mesh relay requests served by this node, by upstream method and outcome",
        ),
        &["method", "outcome"]
    )
    .expect("register infermesh_mesh_relay_requests_total")
});

/// Wall-clock duration of relay request handling on the responder side.
pub static RELAY_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    prometheus::register_histogram_vec!(
        HistogramOpts::new(
            "infermesh_mesh_relay_duration_seconds",
            "Time spent forwarding a relay request to local Ollama",
        )
        .buckets(vec![0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,]),
        &["method"]
    )
    .expect("register infermesh_mesh_relay_duration_seconds")
});

/// Capability exchange failures (handshake-after-TLS step). Used to spot
/// peers that complete TLS but then send malformed JSON.
pub static CAPABILITY_EXCHANGE_FAILURES: LazyLock<IntCounter> = LazyLock::new(|| {
    prometheus::register_int_counter!(Opts::new(
        "infermesh_mesh_capability_exchange_failures_total",
        "Capability-exchange failures after a successful TLS handshake",
    ))
    .expect("register infermesh_mesh_capability_exchange_failures_total")
});

/// Reconnect attempts performed by the health monitor or the startup-time
/// reconnector, labeled by outcome ("success", "failure").
pub static RECONNECT_ATTEMPTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    prometheus::register_int_counter_vec!(
        Opts::new(
            "infermesh_mesh_reconnect_attempts_total",
            "Reconnect attempts to a previously-known peer, by outcome",
        ),
        &["outcome"]
    )
    .expect("register infermesh_mesh_reconnect_attempts_total")
});

/// Convenience for the relay handler: increments the total counter with
/// the right outcome label and observes the duration in one call.
pub fn record_relay(method: &str, success: bool, elapsed_secs: f64) {
    let outcome = if success { "success" } else { "failure" };
    RELAY_REQUESTS_TOTAL
        .with_label_values(&[method, outcome])
        .inc();
    RELAY_DURATION
        .with_label_values(&[method])
        .observe(elapsed_secs);
}

// ── Caller-side per-peer relay metrics ──
//
// The metrics above are the *responder* view: what this node did when a peer
// relayed a request to it. The metrics below are the *caller* view: what
// happened when this node dialed out to a peer to serve a model it lacked.
// They are labeled by peer so a slow or flapping peer is visible before its
// scalar `avg_latency_ms` and status page catch up.

/// Round-trip duration of a relay request this node sent to a mesh peer,
/// labeled by peer. Distinct from `RELAY_DURATION`, which the responder
/// measures for its own local forwarding.
pub static PEER_RELAY_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    prometheus::register_histogram_vec!(
        HistogramOpts::new(
            "infermesh_mesh_peer_relay_duration_seconds",
            "Round-trip duration of a relay request this node sent to a mesh peer",
        )
        .buckets(vec![0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,]),
        &["peer"]
    )
    .expect("register infermesh_mesh_peer_relay_duration_seconds")
});

/// Caller-side relay outcomes per peer. `outcome` is one of "success",
/// "failure", "timeout", "denied", "rate_limited", so failover rate and
/// denial/limit hits are graphable.
pub static PEER_RELAY_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    prometheus::register_int_counter_vec!(
        Opts::new(
            "infermesh_mesh_peer_relay_total",
            "Relay requests this node sent to a mesh peer, by peer and outcome",
        ),
        &["peer", "outcome"]
    )
    .expect("register infermesh_mesh_peer_relay_total")
});

/// How often a mesh request fell through to a fallback peer because an
/// earlier candidate failed. Each retry against a non-first peer counts once.
pub static RELAY_FAILOVER_TOTAL: LazyLock<IntCounter> = LazyLock::new(|| {
    prometheus::register_int_counter!(Opts::new(
        "infermesh_mesh_relay_failover_total",
        "Relay attempts made against a fallback peer after an earlier peer failed",
    ))
    .expect("register infermesh_mesh_relay_failover_total")
});

/// Current routing score per peer (lower is better), refreshed at scrape time
/// from the live peer table. Lets the scorer be watched over time, not only at
/// `/v1/status`.
///
/// This is deliberately *not* written at routing time. A score includes the
/// peer's in-flight request penalty, so sampling it when a request is routed
/// froze one decision's transient value into a gauge and left it there: after
/// a burst of load the gauge could rank a healthy peer worse than a failing
/// one, which is the opposite of what an operator needs to see. Refreshing on
/// scrape keeps the gauge meaning "the peer's standing right now", which is
/// what a gauge reads as.
pub static PEER_ROUTING_SCORE: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    prometheus::register_int_gauge_vec!(
        Opts::new(
            "infermesh_mesh_peer_routing_score",
            "Current routing score for a mesh peer (lower is better)",
        ),
        &["peer"]
    )
    .expect("register infermesh_mesh_peer_routing_score")
});

/// Replace the routing-score gauge with `scores`, dropping any peer no longer
/// present so a disconnected peer's last score does not linger forever.
pub fn publish_routing_scores<'a>(scores: impl IntoIterator<Item = (&'a str, i64)>) {
    PEER_ROUTING_SCORE.reset();
    for (peer, score) in scores {
        PEER_ROUTING_SCORE.with_label_values(&[peer]).set(score);
    }
}

/// Record one caller-side relay attempt against `peer`: bump its outcome
/// counter and observe its round-trip duration. `outcome` is one of
/// "success", "failure", "timeout", "denied", "rate_limited".
pub fn record_peer_relay(peer: &str, outcome: &str, elapsed_secs: f64) {
    PEER_RELAY_TOTAL.with_label_values(&[peer, outcome]).inc();
    PEER_RELAY_DURATION
        .with_label_values(&[peer])
        .observe(elapsed_secs);
}

/// Count one relay attempt that was made only because an earlier peer failed.
pub fn record_failover() {
    RELAY_FAILOVER_TOTAL.inc();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_relay_increments_counters() {
        let before_success = RELAY_REQUESTS_TOTAL
            .with_label_values(&["chat", "success"])
            .get();
        let before_failure = RELAY_REQUESTS_TOTAL
            .with_label_values(&["chat", "failure"])
            .get();
        record_relay("chat", true, 0.1);
        record_relay("chat", false, 0.2);
        assert_eq!(
            RELAY_REQUESTS_TOTAL
                .with_label_values(&["chat", "success"])
                .get(),
            before_success + 1,
        );
        assert_eq!(
            RELAY_REQUESTS_TOTAL
                .with_label_values(&["chat", "failure"])
                .get(),
            before_failure + 1,
        );
    }

    #[test]
    fn capability_failure_counter_increments() {
        let before = CAPABILITY_EXCHANGE_FAILURES.get();
        CAPABILITY_EXCHANGE_FAILURES.inc();
        assert_eq!(CAPABILITY_EXCHANGE_FAILURES.get(), before + 1);
    }

    #[test]
    fn record_peer_relay_labels_by_peer_and_outcome() {
        let before_ok = PEER_RELAY_TOTAL
            .with_label_values(&["node-a", "success"])
            .get();
        let before_denied = PEER_RELAY_TOTAL
            .with_label_values(&["node-a", "denied"])
            .get();
        record_peer_relay("node-a", "success", 0.2);
        record_peer_relay("node-a", "denied", 0.0);
        assert_eq!(
            PEER_RELAY_TOTAL
                .with_label_values(&["node-a", "success"])
                .get(),
            before_ok + 1,
        );
        assert_eq!(
            PEER_RELAY_TOTAL
                .with_label_values(&["node-a", "denied"])
                .get(),
            before_denied + 1,
        );
    }

    #[test]
    fn failover_counter_increments() {
        let before = RELAY_FAILOVER_TOTAL.get();
        record_failover();
        assert_eq!(RELAY_FAILOVER_TOTAL.get(), before + 1);
    }

    /// Peer labels currently exported by the routing-score gauge.
    #[cfg(test)]
    fn exported_score_peers() -> Vec<String> {
        use prometheus::core::Collector;
        Collector::collect(&*PEER_ROUTING_SCORE)
            .iter()
            .flat_map(|mf| mf.get_metric().to_vec())
            .flat_map(|m| m.get_label().to_vec())
            .map(|l| l.value().to_string())
            .collect()
    }

    /// One test rather than several, because the gauge is process-global and
    /// `publish_routing_scores` resets the whole vec, so parallel tests
    /// touching it would clobber each other.
    #[test]
    fn publish_routing_scores_replaces_the_exported_set() {
        publish_routing_scores([("gone-peer", 123), ("kept-peer", 900)]);
        assert_eq!(
            PEER_ROUTING_SCORE.with_label_values(&["gone-peer"]).get(),
            123
        );
        assert!(exported_score_peers().iter().any(|l| l == "gone-peer"));

        // Republishing reflects new values rather than accumulating, and drops
        // a peer that went away so its last score does not linger forever.
        publish_routing_scores([("kept-peer", 5)]);
        assert_eq!(
            PEER_ROUTING_SCORE.with_label_values(&["kept-peer"]).get(),
            5
        );
        let labels = exported_score_peers();
        assert!(
            !labels.iter().any(|l| l == "gone-peer"),
            "stale peer label survived a republish: {labels:?}"
        );
        assert!(labels.iter().any(|l| l == "kept-peer"));
    }
}
