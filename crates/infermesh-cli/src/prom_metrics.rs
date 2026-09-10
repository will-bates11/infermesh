use prometheus::{HistogramOpts, HistogramVec, IntCounterVec, IntGauge, Opts};
use std::sync::LazyLock;

pub static REQUEST_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    prometheus::register_int_counter_vec!(
        Opts::new(
            "infermesh_http_requests_total",
            "Total HTTP requests by path and status code",
        ),
        &["path", "status"]
    )
    .expect("failed to register REQUEST_TOTAL")
});

pub static REQUEST_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    prometheus::register_histogram_vec!(
        HistogramOpts::new(
            "infermesh_http_request_duration_seconds",
            "HTTP request duration in seconds",
        )
        .buckets(vec![
            0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
        ]),
        &["path"]
    )
    .expect("failed to register REQUEST_DURATION")
});

pub static REQUESTS_BY_KEY: LazyLock<IntCounterVec> = LazyLock::new(|| {
    prometheus::register_int_counter_vec!(
        Opts::new(
            "infermesh_http_requests_by_key_total",
            "Authenticated HTTP requests by API key name and status code",
        ),
        &["key", "status"]
    )
    .expect("failed to register REQUESTS_BY_KEY")
});

pub static TOKENS_BY_KEY: LazyLock<IntCounterVec> = LazyLock::new(|| {
    prometheus::register_int_counter_vec!(
        Opts::new(
            "infermesh_http_tokens_by_key_total",
            "Tokens attributed to each API key by kind (prompt or completion)",
        ),
        &["key", "kind"]
    )
    .expect("failed to register TOKENS_BY_KEY")
});

pub static PEERS_CONNECTED: LazyLock<IntGauge> = LazyLock::new(|| {
    prometheus::register_int_gauge!(Opts::new(
        "infermesh_peers_connected",
        "Number of currently connected peers",
    ))
    .expect("failed to register PEERS_CONNECTED")
});
