//! Benchmarks the routing-score hot path. The scorer runs once per
//! candidate peer on every mesh-bound request, so its single-call cost
//! and how it scales with peer count are both interesting.

use criterion::{Criterion, criterion_group, criterion_main};
use infermesh_net::metrics::{PeerMetrics, ScoreWeights};
use std::hint::black_box;
use std::sync::atomic::Ordering;

fn bench_score_default(c: &mut Criterion) {
    let metrics = PeerMetrics::new();
    metrics.successes.store(1_000, Ordering::Relaxed);
    metrics.failures.store(10, Ordering::Relaxed);
    metrics.avg_latency_ms.store(120, Ordering::Relaxed);

    c.bench_function("PeerMetrics::score (default weights)", |b| {
        b.iter(|| black_box(metrics.score()))
    });
}

fn bench_score_custom_weights(c: &mut Criterion) {
    let metrics = PeerMetrics::new();
    metrics.successes.store(1_000, Ordering::Relaxed);
    metrics.failures.store(10, Ordering::Relaxed);
    metrics.avg_latency_ms.store(120, Ordering::Relaxed);
    metrics.consecutive_failures.store(3, Ordering::Relaxed);
    let weights = ScoreWeights {
        active_request_penalty_ms: 150,
        lifetime_failure_weight: 800,
        recent_failure_penalty_ms: 250,
        ..ScoreWeights::default()
    };

    c.bench_function("PeerMetrics::score_with_weights (custom)", |b| {
        b.iter(|| black_box(metrics.score_with_weights(&weights)))
    });
}

fn bench_score_many_peers(c: &mut Criterion) {
    // Simulate ranking 50 peers per request: build a Vec of metrics with
    // varying ages and load, then sort by score the same way mesh routing does.
    let weights = ScoreWeights::default();
    let peers: Vec<PeerMetrics> = (0..50)
        .map(|i| {
            let m = PeerMetrics::new();
            m.successes.store(100 + i, Ordering::Relaxed);
            m.failures.store(i % 7, Ordering::Relaxed);
            m.avg_latency_ms.store(50 + i * 3, Ordering::Relaxed);
            m
        })
        .collect();

    c.bench_function("score 50 peers and sort", |b| {
        b.iter(|| {
            let mut scores: Vec<u64> = peers
                .iter()
                .map(|p| p.score_with_weights(&weights))
                .collect();
            scores.sort();
            black_box(scores);
        })
    });
}

/// What routing pays per candidate peer to hold that peer's advertisement.
///
/// A candidate used to own a `CapabilityMessage`, so building the candidate
/// list deep-copied the whole model catalogue of every peer that matched.
/// It now holds an `Arc` to it. The two are measured side by side at a
/// catalogue size a real Ollama library reaches.
fn bench_candidate_advertisement(c: &mut Criterion) {
    use infermesh_core::capability::{CapabilityMessage, ModelCapability};
    use std::sync::Arc;

    let message = CapabilityMessage {
        kind: "capability".to_string(),
        node_name: "peer".to_string(),
        models: (0..200)
            .map(|i| ModelCapability {
                name: format!("model-{i}:latest"),
                family: Some("llama".to_string()),
                parameter_size: Some("8B".to_string()),
                quantization: Some("Q4_K_M".to_string()),
                capabilities: vec!["completion".to_string()],
                ..Default::default()
            })
            .collect(),
        accepting_requests: true,
        version: 1,
        listen_port: Some(9990),
        reachable: Vec::new(),
        resources: None,
        neighbors: Vec::new(),
    };
    let shared = Arc::new(message.clone());

    c.bench_function("candidate advertisement, 200 models: owned clone", |b| {
        b.iter(|| black_box(message.clone()))
    });
    c.bench_function("candidate advertisement, 200 models: shared (Arc)", |b| {
        b.iter(|| black_box(Arc::clone(&shared)))
    });
}

criterion_group!(
    benches,
    bench_score_default,
    bench_score_custom_weights,
    bench_score_many_peers,
    bench_candidate_advertisement
);
criterion_main!(benches);
