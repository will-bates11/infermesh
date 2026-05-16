//! Mesh-side Prometheus metrics. Registered against the global default
//! registry so they appear in any process that calls `prometheus::gather()`,
//! including the cli's `/metrics` endpoint.

use prometheus::{HistogramOpts, HistogramVec, IntCounter, IntCounterVec, Opts};
use std::sync::LazyLock;

/// Number of relay requests served, labeled by method ("chat", "generate",
/// "embed") and outcome ("success" or "failure").
pub static RELAY_REQUESTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    prometheus::register_int_counter_vec!(
        Opts::new(
            "meshgpu_mesh_relay_requests_total",
            "Mesh relay requests served by this node, by upstream method and outcome",
        ),
        &["method", "outcome"]
    )
    .expect("register meshgpu_mesh_relay_requests_total")
});

/// Wall-clock duration of relay request handling on the responder side.
pub static RELAY_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    prometheus::register_histogram_vec!(
        HistogramOpts::new(
            "meshgpu_mesh_relay_duration_seconds",
            "Time spent forwarding a relay request to local Ollama",
        )
        .buckets(vec![
            0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
        ]),
        &["method"]
    )
    .expect("register meshgpu_mesh_relay_duration_seconds")
});

/// Capability exchange failures (handshake-after-TLS step). Used to spot
/// peers that complete TLS but then send malformed JSON.
pub static CAPABILITY_EXCHANGE_FAILURES: LazyLock<IntCounter> = LazyLock::new(|| {
    prometheus::register_int_counter!(Opts::new(
        "meshgpu_mesh_capability_exchange_failures_total",
        "Capability-exchange failures after a successful TLS handshake",
    ))
    .expect("register meshgpu_mesh_capability_exchange_failures_total")
});

/// Reconnect attempts performed by the health monitor or the startup-time
/// reconnector, labeled by outcome ("success", "failure").
pub static RECONNECT_ATTEMPTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    prometheus::register_int_counter_vec!(
        Opts::new(
            "meshgpu_mesh_reconnect_attempts_total",
            "Reconnect attempts to a previously-known peer, by outcome",
        ),
        &["outcome"]
    )
    .expect("register meshgpu_mesh_reconnect_attempts_total")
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
}
