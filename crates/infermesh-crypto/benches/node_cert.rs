//! Benchmarks NodeCert generation vs. cached-cert reconstruction. Mesh
//! caches the cert bytes once at startup and rebuilds rustls value types
//! per connection; the benchmark below shows the cost difference.

use criterion::{Criterion, criterion_group, criterion_main};
use infermesh_crypto::certs::NodeCert;
use infermesh_crypto::identity::NodeIdentity;
use std::hint::black_box;

fn bench_generate(c: &mut Criterion) {
    let identity = NodeIdentity::generate();
    c.bench_function("NodeCert::generate (rcgen path)", |b| {
        b.iter(|| black_box(NodeCert::generate(&identity).unwrap()))
    });
}

fn bench_cached_views(c: &mut Criterion) {
    let identity = NodeIdentity::generate();
    let cert = NodeCert::generate(&identity).unwrap();
    c.bench_function("NodeCert::cert_der + private_key_der (cached)", |b| {
        b.iter(|| {
            let c = black_box(cert.cert_der());
            let k = black_box(cert.private_key_der());
            (c, k)
        })
    });
}

criterion_group!(benches, bench_generate, bench_cached_views);
criterion_main!(benches);
