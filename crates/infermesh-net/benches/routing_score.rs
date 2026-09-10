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

criterion_group!(
    benches,
    bench_score_default,
    bench_score_custom_weights,
    bench_score_many_peers
);
criterion_main!(benches);
