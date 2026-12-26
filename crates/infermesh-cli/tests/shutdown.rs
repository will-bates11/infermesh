//! Shutdown drains what is in flight (#148).
//!
//! Driven through the real binary with a real signal: the behaviour under
//! test is what a client holding an open response sees when the process is
//! told to stop.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_infermesh");

struct KillOnDrop(Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A UDP port free for both families a moment ago. The daemon binds its mesh
/// port for IPv4 and IPv6 together, so a port that is free on IPv4 alone can
/// still be held by another test's daemon through IPv6.
fn free_mesh_port() -> u16 {
    for _ in 0..50 {
        let Ok(v6) = UdpSocket::bind("[::]:0") else {
            // No IPv6 on this host: the daemon falls back to IPv4 as well.
            return UdpSocket::bind("0.0.0.0:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
        };
        let port = v6.local_addr().unwrap().port();
        // On Linux and macOS that socket already holds the IPv4 side of the
        // port. Release it before checking IPv4, which is the side Windows
        // leaves unchecked.
        drop(v6);
        if UdpSocket::bind(("0.0.0.0", port)).is_ok() {
            return port;
        }
    }
    panic!("no UDP port free on both IPv4 and IPv6");
}

/// A stand-in Ollama that lists one model and streams a chat reply as
/// `chunks` pieces, `gap` apart. Enough chunks and it outlasts any test.
fn slow_backend(chunks: usize, gap: Duration) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || serve_backend_request(stream, chunks, gap));
        }
    });
    format!("http://{addr}")
}

fn serve_backend_request(mut stream: TcpStream, chunks: usize, gap: Duration) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    let _ = reader.read_exact(&mut body);

    let json = |stream: &mut TcpStream, status: &str, body: &str| {
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    };

    if request_line.contains("/api/tags") {
        json(&mut stream, "200 OK", r#"{"models":[{"name":"slow"}]}"#);
    } else if request_line.contains("/api/chat") {
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
             Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
        );
        let mut send = |line: String| {
            let line = format!("{line}\n");
            write!(stream, "{:x}\r\n{line}\r\n", line.len()).and_then(|_| stream.flush())
        };
        for i in 0..chunks {
            let piece = format!(
                r#"{{"model":"slow","message":{{"role":"assistant","content":"t{i} "}},"done":false}}"#
            );
            if send(piece).is_err() {
                return;
            }
            std::thread::sleep(gap);
        }
        let _ = send(
            r#"{"model":"slow","message":{"role":"assistant","content":""},"done":true,"done_reason":"stop","prompt_eval_count":1,"eval_count":1}"#
                .to_string(),
        );
        let _ = write!(stream, "0\r\n\r\n");
    } else {
        json(&mut stream, "404 Not Found", r#"{"error":"not found"}"#);
    }
}

fn start(data_dir: &Path, backend: &str, drain_secs: u64) -> (KillOnDrop, u16) {
    let init = Command::new(BIN)
        .arg("--data-dir")
        .arg(data_dir)
        .args(["init", "--name", "drains"])
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");
    std::fs::write(
        data_dir.join("infermesh.toml"),
        format!("[timeouts]\nshutdown_drain_secs = {drain_secs}\n"),
    )
    .unwrap();

    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mesh_port = free_mesh_port();
    let child = Command::new(BIN)
        .arg("--data-dir")
        .arg(data_dir)
        .args(["start", "--port", &port.to_string()])
        .args(["--mesh-port", &mesh_port.to_string()])
        .args(["--ollama-url", backend])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "daemon never listened");
        std::thread::sleep(Duration::from_millis(50));
    }
    (KillOnDrop(child), port)
}

/// Open a streaming chat request and return once the first token has arrived,
/// so the response is unmistakably in flight.
fn open_stream(port: u16) -> BufReader<TcpStream> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let body = r#"{"model":"slow","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
    write!(
        stream,
        "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut reader = BufReader::new(stream);
    let mut seen = String::new();
    while !seen.contains("t0") {
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "stream closed before the first token: {seen}"
        );
        seen.push_str(&line);
    }
    reader
}

fn rest_of(mut reader: BufReader<TcpStream>) -> String {
    let mut rest = String::new();
    // A read error here is the truncation this whole change exists to
    // prevent, so it is reported with whatever did arrive.
    let _ = reader.read_to_string(&mut rest);
    rest
}

fn sigterm(child: &Child) {
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

fn wait_for_exit(daemon: &mut KillOnDrop, within: Duration) -> Duration {
    let started = Instant::now();
    loop {
        if daemon.0.try_wait().unwrap().is_some() {
            return started.elapsed();
        }
        assert!(
            started.elapsed() < within,
            "daemon still running {within:?} after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// A reply that is being streamed when the daemon is told to stop used to be
/// cut off about a second later, mid-token and with no terminal event.
#[test]
fn a_stream_in_flight_at_sigterm_is_allowed_to_finish() {
    let dir = tempfile::TempDir::new().unwrap();
    // Six tokens, 400ms apart: about 2.4s, well past the old cut-off and
    // well inside the 20s drain.
    let backend = slow_backend(6, Duration::from_millis(400));
    let (mut daemon, port) = start(dir.path(), &backend, 20);

    let reader = open_stream(port);
    sigterm(&daemon.0);

    // New work is refused as soon as the drain starts.
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        TcpStream::connect(("127.0.0.1", port)).is_err(),
        "a draining daemon must not accept new connections"
    );

    let rest = rest_of(reader);
    assert!(rest.contains("t5"), "the last token must arrive: {rest}");
    assert!(
        rest.contains("data: [DONE]"),
        "the stream must end the way a complete one does: {rest}"
    );
    assert!(!rest.contains("server_shutdown"), "{rest}");

    // And the daemon exits once that request is done, without sitting out
    // the rest of the drain window.
    wait_for_exit(&mut daemon, Duration::from_secs(5));
}

/// A request that outlasts the drain window is ended on purpose, with an
/// event that says so, not by the socket closing under it.
#[test]
fn a_stream_still_running_at_the_drain_deadline_ends_with_an_error_event() {
    let dir = tempfile::TempDir::new().unwrap();
    // Effectively endless: a token a second for ten minutes.
    let backend = slow_backend(600, Duration::from_secs(1));
    let (mut daemon, port) = start(dir.path(), &backend, 1);

    let reader = open_stream(port);
    sigterm(&daemon.0);
    let rest = rest_of(reader);

    assert!(rest.contains("event: error"), "{rest}");
    assert!(rest.contains("server_shutdown"), "{rest}");
    assert!(
        !rest.contains("[DONE]"),
        "an interrupted reply must not look complete: {rest}"
    );
    // One second of drain plus the flush grace, with room to spare.
    wait_for_exit(&mut daemon, Duration::from_secs(5));
}

/// A drain of zero restores the old behaviour for anyone who wants it.
#[test]
fn a_zero_drain_stops_at_once() {
    let dir = tempfile::TempDir::new().unwrap();
    let backend = slow_backend(600, Duration::from_secs(1));
    let (mut daemon, port) = start(dir.path(), &backend, 0);
    let _reader = open_stream(port);
    sigterm(&daemon.0);
    wait_for_exit(&mut daemon, Duration::from_secs(3));
}
