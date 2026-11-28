//! Regression test for #33 / #15: the backend HTTP client must not apply a
//! *total* request deadline to a streamed inference body, or long
//! generations get cut off mid-stream. We stand up a mock server that
//! dribbles an NDJSON body out over several seconds (longer than the
//! configured timeout, but with idle gaps shorter than it) and assert the
//! whole stream is delivered.

use infermesh_core::backend::Backend;
use infermesh_core::backend_ollama::OllamaBackend;
use infermesh_core::ollama_types::OllamaGenerateRequest;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_stream::StreamExt;

#[tokio::test]
async fn streaming_generation_outlives_the_total_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Mock backend: emit 4 NDJSON lines, 1s apart, so the body takes ~3s to
    // arrive in full. The backend is configured with a 2s timeout. A total
    // request deadline (the bug) aborts this around 2s; a per-read idle
    // timeout (the fix) lets it run because each gap (1s) is under 2s.
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        // Drain the request; we don't need to parse it.
        let mut buf = [0u8; 2048];
        let _ = sock.read(&mut buf).await.unwrap();
        sock.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        for i in 1..=4u32 {
            let line = format!("{{\"model\":\"m\",\"response\":\"chunk{i}\",\"done\":false}}\n");
            sock.write_all(line.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
            if i < 4 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        let _ = sock.shutdown().await;
    });

    let backend = OllamaBackend::with_timeout(&format!("http://{addr}"), 2).unwrap();
    let req = OllamaGenerateRequest {
        model: "m".into(),
        prompt: "hi".into(),
        stream: true,
        system: None,
        options: None,
        stream_options: None,
    };
    let mut stream = backend.generate(&req).await.expect("request should start");

    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.expect("stream must not error before EOF");
        body.extend_from_slice(&bytes);
    }
    server.await.unwrap();

    let text = String::from_utf8(body).unwrap();
    for i in 1..=4 {
        assert!(
            text.contains(&format!("chunk{i}")),
            "missing chunk{i}; the stream was cut short: {text:?}",
        );
    }
}
