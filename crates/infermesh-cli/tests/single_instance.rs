//! One data directory hosts at most one daemon (#144).
//!
//! These drive the real binary, because the property under test is about
//! processes: a second `start` must be refused while the first is alive, and
//! must succeed once it is dead however it died.

use std::net::{TcpListener, UdpSocket};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_infermesh");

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

/// A TCP port and a UDP port that were free a moment ago.
fn free_ports() -> (u16, u16) {
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    (tcp.local_addr().unwrap().port(), free_mesh_port())
}

fn start(data_dir: &Path) -> Child {
    let (port, mesh_port) = free_ports();
    Command::new(BIN)
        .arg("--data-dir")
        .arg(data_dir)
        .args(["start", "--port", &port.to_string()])
        .args(["--mesh-port", &mesh_port.to_string()])
        // Nothing listens here; the daemon starts regardless and no request
        // is ever sent to it.
        .args(["--ollama-url", "http://127.0.0.1:1"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn infermesh start")
}

/// The pid in `daemon.json`, once a daemon has recorded itself there.
fn recorded_pid(data_dir: &Path) -> Option<u32> {
    let body = std::fs::read_to_string(data_dir.join("daemon.json")).ok()?;
    let record: serde_json::Value = serde_json::from_str(&body).ok()?;
    record["pid"].as_u64().map(|p| p as u32)
}

fn wait_for_record(data_dir: &Path, pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while recorded_pid(data_dir) != Some(pid) {
        assert!(
            Instant::now() < deadline,
            "daemon {pid} never recorded itself in daemon.json"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct KillOnDrop(Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn second_start_on_a_data_directory_is_refused_and_changes_nothing() {
    let dir = tempfile::TempDir::new().unwrap();
    let init = Command::new(BIN)
        .arg("--data-dir")
        .arg(dir.path())
        .args(["init", "--name", "only-one"])
        .output()
        .unwrap();
    assert!(init.status.success(), "init failed: {init:?}");

    let first = KillOnDrop(start(dir.path()));
    let first_pid = first.0.id();
    wait_for_record(dir.path(), first_pid);
    let record_before = std::fs::read_to_string(dir.path().join("daemon.json")).unwrap();

    // Different ports, so this is not caught by a bind failure. Before the
    // lock this came up as a second node with the same identity.
    let second = start(dir.path()).wait_with_output().unwrap();
    assert!(
        !second.status.success(),
        "a second daemon on the same data directory must not start"
    );
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(stderr.contains("already running"), "{stderr}");
    assert!(
        stderr.contains("only-one") && stderr.contains(&first_pid.to_string()),
        "the refusal should name the running daemon: {stderr}"
    );

    // The refused start must not have touched the first daemon's record,
    // neither overwriting it on the way up nor deleting it on the way out.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("daemon.json")).unwrap(),
        record_before,
        "the running daemon's record must be untouched"
    );

    // Killed outright: no shutdown handler runs, so the lock file and the
    // record are both left behind. Neither may block the next start.
    drop(first);
    assert_eq!(recorded_pid(dir.path()), Some(first_pid), "stale record");

    let third = KillOnDrop(start(dir.path()));
    wait_for_record(dir.path(), third.0.id());
}
