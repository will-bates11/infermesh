//! The daemon serves its own API without waiting on its peers (#155).
//!
//! Driven through the real binary: the property is how long a freshly started
//! process takes to answer, which no in-process test observes.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_infermesh");

/// The default per-peer connect timeout. Startup used to block for this long
/// when a saved peer was unreachable.
const PEER_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

struct KillOnDrop(Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn init(data_dir: &Path, name: &str) {
    let out = Command::new(BIN)
        .arg("--data-dir")
        .arg(data_dir)
        .args(["init", "--name", name])
        .output()
        .unwrap();
    assert!(out.status.success(), "init failed: {out:?}");
}

/// An address nothing answers on: a UDP port that was free a moment ago.
fn dead_mesh_addr() -> String {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.local_addr().unwrap().to_string()
}

fn start(data_dir: &Path, extra: &[&str]) -> (KillOnDrop, u16) {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mesh_port = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(BIN)
        .arg("--data-dir")
        .arg(data_dir)
        .args(["start", "--port", &port.to_string()])
        .args(["--mesh-port", &mesh_port.to_string()])
        .args(["--ollama-url", "http://127.0.0.1:1"])
        .args(extra)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn infermesh start");
    (KillOnDrop(child), port)
}

fn health_is_ok(port: u16) -> bool {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    if stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response.starts_with("HTTP/1.1 200")
}

/// How long until `/health` answers, or a panic if it never does.
fn time_to_healthy(port: u16) -> Duration {
    let started = Instant::now();
    let give_up = PEER_CONNECT_TIMEOUT * 3;
    while !health_is_ok(port) {
        assert!(
            started.elapsed() < give_up,
            "the daemon never answered /health"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    started.elapsed()
}

/// Comfortably under the connect timeout, with room for a loaded machine.
fn assert_did_not_wait_for_peers(elapsed: Duration, what: &str) {
    assert!(
        elapsed < PEER_CONNECT_TIMEOUT / 2,
        "{what}: /health took {elapsed:?}, so startup waited on an unreachable peer"
    );
}

#[test]
fn an_unreachable_saved_peer_does_not_delay_the_api() {
    let dir = tempfile::TempDir::new().unwrap();
    init(dir.path(), "waits-for-nobody");

    // A machine that is switched off: a saved peer at an address where
    // nothing is listening.
    let peers = serde_json::json!({
        "peers": [{
            "addr": dead_mesh_addr(),
            "public_key": vec![7u8; 32],
            "node_name": "switched-off",
        }]
    });
    std::fs::write(dir.path().join("peers.json"), peers.to_string()).unwrap();

    let (_daemon, port) = start(dir.path(), &[]);
    assert_did_not_wait_for_peers(time_to_healthy(port), "saved peer");
}

#[test]
fn an_unreachable_connect_peer_does_not_delay_the_api() {
    // An invite for a node that is not running, minted by a second identity.
    let other = tempfile::TempDir::new().unwrap();
    init(other.path(), "not-running");
    let invite = Command::new(BIN)
        .arg("--data-dir")
        .arg(other.path())
        .args(["invite", "create", "--addr", &dead_mesh_addr()])
        .output()
        .unwrap();
    assert!(invite.status.success(), "{invite:?}");
    let code = String::from_utf8(invite.stdout).unwrap();

    let dir = tempfile::TempDir::new().unwrap();
    init(dir.path(), "waits-for-nobody");
    let (_daemon, port) = start(dir.path(), &["--connect", code.trim()]);
    assert_did_not_wait_for_peers(time_to_healthy(port), "--connect peer");
}

#[test]
fn a_malformed_connect_invite_is_still_a_startup_error() {
    // Moving the dial to the background must not turn a bad invite into a
    // daemon that starts and quietly never connects.
    let dir = tempfile::TempDir::new().unwrap();
    init(dir.path(), "strict");
    let (mut daemon, _port) = start(dir.path(), &["--connect", "mesh3-not-an-invite"]);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            assert!(!status.success(), "a bad invite must fail the start");
            break;
        }
        assert!(Instant::now() < deadline, "the daemon kept running");
        std::thread::sleep(Duration::from_millis(50));
    }
}
