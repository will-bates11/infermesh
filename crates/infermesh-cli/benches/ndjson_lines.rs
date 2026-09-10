//! Benchmarks the NDJSON line splitter used by all four streaming paths.
//! The hot regime is: many short JSON objects per response, each ~120 bytes,
//! arriving in irregular chunks. The previous Vec<u8>::drain implementation
//! was O(remaining_buffer_size) per line; the BytesMut::split_to version
//! used here is O(1). We bench against the old implementation to confirm
//! the gap.

use bytes::BytesMut;
use criterion::{Criterion, criterion_group, criterion_main};
use infermesh::handlers::common::pop_ndjson_line;
use std::hint::black_box;

const SAMPLE_CHUNK: &str =
    r#"{"model":"llama3:8b","message":{"role":"assistant","content":"hi"},"done":false}"#;

fn make_stream(line_count: usize) -> BytesMut {
    let mut buf = BytesMut::with_capacity((SAMPLE_CHUNK.len() + 1) * line_count);
    for _ in 0..line_count {
        buf.extend_from_slice(SAMPLE_CHUNK.as_bytes());
        buf.extend_from_slice(b"\n");
    }
    buf
}

/// Old implementation kept here only as a benchmark baseline.
/// Allocates a new Vec on each line and pays O(n) drain cost.
#[allow(dead_code)]
fn pop_ndjson_line_legacy(buffer: &mut Vec<u8>) -> Option<String> {
    loop {
        let pos = buffer.iter().position(|&b| b == b'\n')?;
        let line_bytes = buffer[..pos].to_vec();
        buffer.drain(..=pos);
        match String::from_utf8(line_bytes) {
            Ok(s) => {
                let trimmed = s.trim().to_string();
                if !trimmed.is_empty() {
                    return Some(trimmed);
                }
            }
            Err(_) => continue,
        }
    }
}

fn bench_pop_bytesmut(c: &mut Criterion) {
    c.bench_function("pop_ndjson_line BytesMut x100", |b| {
        b.iter(|| {
            let mut buf = make_stream(100);
            while let Some(line) = pop_ndjson_line(&mut buf) {
                black_box(line);
            }
        })
    });
}

fn bench_pop_legacy_vec(c: &mut Criterion) {
    c.bench_function("pop_ndjson_line legacy Vec<u8>::drain x100", |b| {
        b.iter(|| {
            let mut buf: Vec<u8> = make_stream(100).to_vec();
            while let Some(line) = pop_ndjson_line_legacy(&mut buf) {
                black_box(line);
            }
        })
    });
}

criterion_group!(benches, bench_pop_bytesmut, bench_pop_legacy_vec);
criterion_main!(benches);
