//! Finding the daemon that a data directory belongs to.
//!
//! `--data-dir` names a node, and every subcommand that touches state on disk
//! honours it. The read-only commands (`status`, `models`) talk to a running
//! daemon over HTTP instead, and they used to default to `127.0.0.1:8080` no
//! matter which directory was named. On a host running several nodes, which is
//! how this project is developed and tested, they answered confidently about
//! whichever node happened to hold the default port.
//!
//! `infermesh start` now records where it is listening in the data directory,
//! and the read-only commands read that record back. An explicit `--host` or
//! `--port` still wins, so nothing that worked before stops working.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

/// Name of the endpoint record inside the data directory.
pub const ENDPOINT_FILE: &str = "daemon.json";

/// Name of the lock file that marks a data directory as in use by a daemon.
pub const LOCK_FILE: &str = "daemon.lock";

/// Proof that this process is the only daemon running from a data directory.
///
/// Two daemons on one directory are two live nodes with one identity key.
/// Peers key their connection table by public key, so the pair fight over one
/// slot on every peer; both rewrite `peers.json` and `rate_limiter.json` from
/// their own view; and the second overwrites `daemon.json`, so `status` and
/// `models` silently start answering about a different process. The collision
/// used to be caught only when both happened to want the same port.
///
/// The lock is an advisory lock on an open file, not the pid recorded in
/// `daemon.json`. The kernel drops it when the process dies however it dies,
/// so a daemon killed outright does not block the next start, and a recycled
/// pid cannot be mistaken for a live daemon. Hold the value for as long as the
/// daemon runs; dropping it releases the directory.
#[derive(Debug)]
pub struct InstanceLock {
    // Never read. Keeping the handle open is what holds the lock.
    _file: fs::File,
}

/// Why a data directory could not be claimed.
#[derive(Debug, thiserror::Error)]
pub enum InstanceLockError {
    #[error("{}", already_running_message(.data_dir, .running.as_deref()))]
    AlreadyRunning {
        data_dir: PathBuf,
        /// What the running daemon recorded about itself, when readable.
        running: Option<Box<DaemonEndpoint>>,
    },
    #[error("could not lock the data directory {}: {source}", .data_dir.display())]
    Io {
        data_dir: PathBuf,
        source: io::Error,
    },
}

fn http_url(host: &str, port: u16) -> String {
    // Bare IPv6 literals need bracketing in a URL authority.
    if host.parse::<IpAddr>().is_ok_and(|ip| ip.is_ipv6()) {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

fn already_running_message(data_dir: &Path, running: Option<&DaemonEndpoint>) -> String {
    let who = match running {
        Some(d) => format!(
            " (node \"{}\", pid {}, {})",
            d.node_name,
            d.pid,
            http_url(&d.dial_host(), d.port)
        ),
        None => String::new(),
    };
    format!(
        "a daemon is already running in the data directory {}{who}.\n\
         Stop it first, or use a different --data-dir.",
        data_dir.display()
    )
}

impl InstanceLock {
    /// Claim `data_dir` for this process, or say who already holds it.
    ///
    /// Call before binding any port or touching any state file, so a refused
    /// start has changed nothing. The directory must exist; `start` requires
    /// an identity in it, and `proxy` has nothing to protect in a directory
    /// that is not there.
    pub fn acquire(data_dir: &Path) -> Result<Self, InstanceLockError> {
        let io_err = |source| InstanceLockError::Io {
            data_dir: data_dir.to_path_buf(),
            source,
        };
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(data_dir.join(LOCK_FILE))
            .map_err(io_err)?;
        // Called through the trait on purpose. std gained an inherent
        // `File::try_lock` in 1.89 with its own error type; naming the trait
        // keeps this the same call on every supported toolchain.
        match fs4::FileExt::try_lock(&file) {
            Ok(()) => Ok(Self { _file: file }),
            Err(fs4::TryLockError::WouldBlock) => Err(InstanceLockError::AlreadyRunning {
                data_dir: data_dir.to_path_buf(),
                running: DaemonEndpoint::load(data_dir).map(Box::new),
            }),
            Err(fs4::TryLockError::Error(source)) => Err(io_err(source)),
        }
    }
}

/// Where a running daemon can be reached, as it recorded itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonEndpoint {
    /// Address the proxy bound to, verbatim. May be a wildcard; see
    /// [`DaemonEndpoint::dial_host`].
    pub host: String,
    pub port: u16,
    /// Process id of the daemon that wrote the record. Recorded so a stale
    /// file left by a killed daemon can be recognised for what it is rather
    /// than reported as a connection failure.
    pub pid: u32,
    /// Node name the daemon advertises, used to tell the operator which node
    /// they are actually being shown.
    pub node_name: String,
    /// Inference backend the daemon resolved at startup. `/v1/status` reports
    /// model names only, so a command that wants the parameter size and
    /// quantization has to ask the backend, and on a host running several
    /// nodes the caller's own config is the wrong place to look for it.
    /// Defaulted so a record written by an older daemon still loads.
    #[serde(default)]
    pub backend_url: Option<String>,
    /// UDP port the mesh listener bound to. `None` for `infermesh proxy`,
    /// which has no mesh, and for a record written by an older daemon.
    /// `invite create` reads it so the invite names the port this node is
    /// actually listening on rather than the configured or default one.
    #[serde(default)]
    pub mesh_port: Option<u16>,
}

impl DaemonEndpoint {
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(ENDPOINT_FILE)
    }

    /// Record the endpoint. Called once the proxy has bound, so the file only
    /// ever describes an address that was actually listening.
    pub fn write(
        data_dir: &Path,
        host: &str,
        port: u16,
        node_name: &str,
        backend_url: &str,
        mesh_port: Option<u16>,
    ) -> io::Result<()> {
        let record = Self {
            host: host.to_string(),
            port,
            pid: std::process::id(),
            node_name: node_name.to_string(),
            backend_url: Some(backend_url.to_string()),
            mesh_port,
        };
        let body = serde_json::to_string_pretty(&record)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        fs::write(Self::path(data_dir), body)
    }

    /// Drop the record on shutdown. Best effort: a daemon that is killed
    /// leaves the file behind, which is why readers verify it rather than
    /// trusting it.
    ///
    /// Only this process's own record is removed. [`InstanceLock`] keeps a
    /// second daemon from starting here at all, but the record is how the CLI
    /// finds a running node, so deleting one that names another process is
    /// never right, whatever led to it.
    pub fn remove(data_dir: &Path) {
        if Self::load(data_dir).is_some_and(|d| d.pid != std::process::id()) {
            return;
        }
        let path = Self::path(data_dir);
        if let Err(e) = fs::remove_file(&path)
            && e.kind() != io::ErrorKind::NotFound
        {
            tracing::debug!(path = %path.display(), error = %e, "could not remove daemon record");
        }
    }

    /// Read the record, if there is a readable and parseable one. A missing
    /// file is the normal case (no daemon has run from this directory), and a
    /// damaged one is not worth failing a read-only command over: both fall
    /// back to the configured proxy address.
    pub fn load(data_dir: &Path) -> Option<Self> {
        let path = Self::path(data_dir);
        let body = fs::read_to_string(&path).ok()?;
        match serde_json::from_str::<Self>(&body) {
            Ok(record) => Some(record),
            Err(e) => {
                tracing::debug!(path = %path.display(), error = %e, "ignoring damaged daemon record");
                None
            }
        }
    }

    /// Host to actually dial. A daemon told to bind every interface records
    /// the wildcard it was given, and connecting to `0.0.0.0` is not something
    /// to rely on, so wildcards become the matching loopback address.
    pub fn dial_host(&self) -> String {
        normalize_host(&self.host)
    }
}

/// Map a wildcard bind address to the loopback address a client can dial.
/// Anything else (a hostname, a specific interface address) is left alone.
fn normalize_host(host: &str) -> String {
    match host.parse::<IpAddr>() {
        Ok(ip) if ip.is_unspecified() => if ip.is_ipv6() { "::1" } else { "127.0.0.1" }.to_string(),
        _ => host.to_string(),
    }
}

/// Where a resolved address came from, so the command can say which node it
/// is about to describe and explain itself when the connection fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The operator pinned at least one half with `--host`/`--port`, so the
    /// endpoint is theirs to explain, not the record's.
    Flags,
    /// The whole address came from the daemon record in the data directory,
    /// which therefore also identifies the node on the other end.
    Record,
    /// Neither: `[proxy]` in infermesh.toml, or its built-in defaults.
    Config,
}

/// A resolved daemon address plus enough context to explain it.
#[derive(Debug, Clone)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub origin: Origin,
    /// Node name from the record, when the record was used.
    pub node_name: Option<String>,
    /// Process id from the record, when the record was used.
    pub pid: Option<u32>,
    /// The daemon's own inference backend, when the record supplied it. The
    /// only trustworthy source for model detail the status endpoint omits.
    pub backend_url: Option<String>,
}

impl Target {
    pub fn base_url(&self) -> String {
        http_url(&self.host, self.port)
    }

    /// One line for stderr saying which node is being queried and why that
    /// one. Only worth printing when the record chose it, since that is the
    /// case the operator cannot infer from the command line.
    pub fn note(&self) -> Option<String> {
        if self.origin != Origin::Record {
            return None;
        }
        let name = self.node_name.as_deref().unwrap_or("unknown");
        Some(format!(
            "Querying node \"{name}\" at {}:{} (recorded by its daemon in {ENDPOINT_FILE}).",
            self.host, self.port,
        ))
    }

    /// Advice appended to a connection failure, tailored to how the address
    /// was chosen. A stale record is the one failure mode that looks like a
    /// dead daemon but is really a leftover file.
    pub fn failure_hint(&self) -> String {
        match self.origin {
            Origin::Record => {
                let name = self.node_name.as_deref().unwrap_or("unknown");
                let pid = self.pid.map(|p| format!(" (pid {p})")).unwrap_or_default();
                format!(
                    "This address was recorded by node \"{name}\"{pid} in {ENDPOINT_FILE}. \
                     If that daemon was killed the record is stale; start it again, or \
                     pass --host/--port to query a different node."
                )
            }
            Origin::Config => "No daemon has recorded itself in this data directory, so this \
                 address came from [proxy] in infermesh.toml. Run `infermesh start` \
                 in this data directory, or pass --host/--port."
                .to_string(),
            Origin::Flags => {
                "Check that a daemon is listening on the address you passed.".to_string()
            }
        }
    }
}

/// Resolve which daemon a read-only command should talk to.
///
/// Precedence, highest first: the explicit flag, the record written by
/// `infermesh start` in this data directory, then `[proxy]` in infermesh.toml.
/// Host and port are resolved independently so `--port 8081` alone still
/// works against a recorded host, but the recorded *identity* (node name,
/// pid, backend) only survives when neither half was overridden.
pub fn resolve(
    data_dir: &Path,
    host_flag: Option<String>,
    port_flag: Option<u16>,
    config_host: &str,
    config_port: u16,
) -> Target {
    let record = DaemonEndpoint::load(data_dir);

    let host = match host_flag {
        Some(ref h) => normalize_host(h),
        None => match record.as_ref() {
            Some(r) => r.dial_host(),
            None => normalize_host(config_host),
        },
    };
    let port = match port_flag {
        Some(p) => p,
        None => match record.as_ref() {
            Some(r) => r.port,
            None => config_port,
        },
    };

    // The record identifies a node only when the whole address came from it.
    // Override either half and the endpoint may well be a different node, so
    // the recorded name, pid and backend stop applying: attaching them anyway
    // would reintroduce the confident-but-wrong answer this all exists to
    // stop. The address itself still stands; only the identity is dropped.
    let identifies_the_node = record.is_some() && host_flag.is_none() && port_flag.is_none();
    let origin = if identifies_the_node {
        Origin::Record
    } else if host_flag.is_some() || port_flag.is_some() {
        Origin::Flags
    } else {
        Origin::Config
    };

    let record = identifies_the_node.then_some(record).flatten();
    Target {
        host,
        port,
        origin,
        node_name: record.as_ref().map(|r| r.node_name.clone()),
        pid: record.as_ref().map(|r| r.pid),
        backend_url: record.and_then(|r| r.backend_url),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_record(dir: &Path, port: u16, name: &str) {
        DaemonEndpoint::write(dir, "127.0.0.1", port, name, "http://127.0.0.1:11434", None)
            .expect("write record");
    }

    #[test]
    fn a_recorded_daemon_is_preferred_over_the_configured_default() {
        let dir = TempDir::new().expect("tempdir");
        write_record(dir.path(), 8081, "node-b");

        let t = resolve(dir.path(), None, None, "127.0.0.1", 8080);
        assert_eq!(t.port, 8081, "the recorded port should win over [proxy]");
        assert_eq!(t.origin, Origin::Record);
        assert_eq!(t.node_name.as_deref(), Some("node-b"));
        assert!(t.note().is_some(), "the operator should be told which node");
    }

    #[test]
    fn an_explicit_flag_still_wins() {
        let dir = TempDir::new().expect("tempdir");
        write_record(dir.path(), 8081, "node-b");

        let t = resolve(
            dir.path(),
            Some("10.0.0.5".into()),
            Some(9000),
            "127.0.0.1",
            8080,
        );
        assert_eq!(t.host, "10.0.0.5");
        assert_eq!(t.port, 9000);
        assert_eq!(t.origin, Origin::Flags);
        assert!(
            t.note().is_none(),
            "nothing to explain when both halves were given"
        );
    }

    #[test]
    fn half_a_flag_still_reads_the_record_for_the_other_half() {
        let dir = TempDir::new().expect("tempdir");
        DaemonEndpoint::write(
            dir.path(),
            "192.168.1.9",
            8081,
            "node-b",
            "http://127.0.0.1:11435",
            None,
        )
        .expect("write");

        let t = resolve(dir.path(), None, Some(9000), "127.0.0.1", 8080);
        assert_eq!(t.host, "192.168.1.9", "host should come from the record");
        assert_eq!(t.port, 9000, "port should come from the flag");
    }

    #[test]
    fn overriding_half_the_address_drops_the_recorded_identity() {
        // The point of the record is not to guess. `--port 8082` against
        // node-b's directory reaches whatever is on 8082, which is very
        // probably not node-b, so nothing may claim it is.
        let dir = TempDir::new().expect("tempdir");
        write_record(dir.path(), 8081, "node-b");

        let t = resolve(dir.path(), None, Some(8082), "127.0.0.1", 8080);
        assert_eq!(t.port, 8082);
        assert_eq!(
            t.node_name, None,
            "the record no longer describes the endpoint being queried"
        );
        assert!(
            t.note().is_none(),
            "naming node-b while querying port 8082 is exactly the wrong answer"
        );
        assert_eq!(
            t.backend_url, None,
            "model detail must not be pulled from a node we are not querying"
        );
        assert_eq!(t.origin, Origin::Flags);
    }

    #[test]
    fn without_a_record_the_config_supplies_the_address() {
        let dir = TempDir::new().expect("tempdir");
        let t = resolve(dir.path(), None, None, "127.0.0.1", 8080);
        assert_eq!((t.host.as_str(), t.port), ("127.0.0.1", 8080));
        assert_eq!(t.origin, Origin::Config);
        assert!(t.failure_hint().contains("infermesh start"));
    }

    #[test]
    fn the_record_carries_the_daemons_own_backend() {
        let dir = TempDir::new().expect("tempdir");
        DaemonEndpoint::write(
            dir.path(),
            "127.0.0.1",
            8081,
            "node-b",
            "http://127.0.0.1:11435",
            None,
        )
        .expect("write");

        let t = resolve(dir.path(), None, None, "127.0.0.1", 8080);
        assert_eq!(
            t.backend_url.as_deref(),
            Some("http://127.0.0.1:11435"),
            "model detail must come from the queried node's backend, not this command's config"
        );
    }

    #[test]
    fn a_record_written_before_backends_were_recorded_still_loads() {
        let dir = TempDir::new().expect("tempdir");
        fs::write(
            DaemonEndpoint::path(dir.path()),
            r#"{"host":"127.0.0.1","port":8081,"pid":1,"node_name":"node-b"}"#,
        )
        .expect("write old-shape record");

        let t = resolve(dir.path(), None, None, "127.0.0.1", 8080);
        assert_eq!(
            t.port, 8081,
            "an older record must still resolve the address"
        );
        assert_eq!(t.backend_url, None, "it just has no backend to offer");
    }

    #[test]
    fn a_damaged_record_falls_back_instead_of_failing() {
        let dir = TempDir::new().expect("tempdir");
        fs::write(DaemonEndpoint::path(dir.path()), "{not json").expect("write junk");

        let t = resolve(dir.path(), None, None, "127.0.0.1", 8080);
        assert_eq!(t.port, 8080);
        assert_eq!(t.origin, Origin::Config);
    }

    #[test]
    fn a_wildcard_bind_is_dialled_on_loopback() {
        let dir = TempDir::new().expect("tempdir");
        DaemonEndpoint::write(
            dir.path(),
            "0.0.0.0",
            8082,
            "node-c",
            "http://127.0.0.1:11434",
            None,
        )
        .expect("write");
        assert_eq!(
            resolve(dir.path(), None, None, "127.0.0.1", 8080).host,
            "127.0.0.1"
        );

        DaemonEndpoint::write(
            dir.path(),
            "::",
            8082,
            "node-c",
            "http://127.0.0.1:11434",
            None,
        )
        .expect("write");
        let t = resolve(dir.path(), None, None, "127.0.0.1", 8080);
        assert_eq!(t.host, "::1");
        assert_eq!(
            t.base_url(),
            "http://[::1]:8082",
            "IPv6 literals need brackets"
        );
    }

    #[test]
    fn removing_the_record_leaves_nothing_to_resolve() {
        let dir = TempDir::new().expect("tempdir");
        write_record(dir.path(), 8081, "node-b");
        DaemonEndpoint::remove(dir.path());
        assert!(DaemonEndpoint::load(dir.path()).is_none());
        // Removing again is not an error.
        DaemonEndpoint::remove(dir.path());
    }

    #[test]
    fn a_stale_record_explains_itself_on_failure() {
        let dir = TempDir::new().expect("tempdir");
        write_record(dir.path(), 8081, "node-b");
        let hint = resolve(dir.path(), None, None, "127.0.0.1", 8080).failure_hint();
        assert!(
            hint.contains("node-b"),
            "the hint should name the node: {hint}"
        );
        assert!(
            hint.contains("stale"),
            "the hint should raise staleness: {hint}"
        );
    }

    #[test]
    fn a_data_directory_is_claimed_by_one_daemon_at_a_time() {
        let dir = TempDir::new().unwrap();
        let first = InstanceLock::acquire(dir.path()).expect("an unused directory can be claimed");

        let err = InstanceLock::acquire(dir.path()).expect_err("a second claim must be refused");
        assert!(
            matches!(err, InstanceLockError::AlreadyRunning { .. }),
            "{err:?}"
        );

        // Releasing it, which is also what the kernel does when the holder
        // dies, frees the directory with no cleanup step.
        drop(first);
        InstanceLock::acquire(dir.path()).expect("released directory can be claimed again");
    }

    #[test]
    fn a_leftover_lock_file_does_not_block_a_start() {
        // After a daemon is killed the file stays on disk. It is the lock on
        // an open handle that matters, not the file existing.
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join(LOCK_FILE), b"").unwrap();
        InstanceLock::acquire(dir.path()).expect("a stale lock file is not a held lock");
    }

    #[test]
    fn refusal_names_the_running_daemon() {
        let dir = TempDir::new().unwrap();
        let _held = InstanceLock::acquire(dir.path()).unwrap();
        write_record(dir.path(), 8103, "node-c");

        let msg = InstanceLock::acquire(dir.path()).unwrap_err().to_string();
        assert!(msg.contains("already running"), "{msg}");
        assert!(msg.contains("node-c"), "{msg}");
        assert!(msg.contains("8103"), "{msg}");
        assert!(msg.contains(&std::process::id().to_string()), "{msg}");
        assert!(msg.contains("--data-dir"), "{msg}");
    }

    #[test]
    fn refusal_still_makes_sense_without_a_record() {
        let dir = TempDir::new().unwrap();
        let _held = InstanceLock::acquire(dir.path()).unwrap();
        let msg = InstanceLock::acquire(dir.path()).unwrap_err().to_string();
        assert!(msg.contains("already running"), "{msg}");
    }

    #[test]
    fn claiming_a_missing_directory_is_an_error_not_a_panic() {
        let dir = TempDir::new().unwrap();
        let err = InstanceLock::acquire(&dir.path().join("absent")).unwrap_err();
        assert!(matches!(err, InstanceLockError::Io { .. }), "{err:?}");
    }

    #[test]
    fn remove_leaves_another_processes_record_alone() {
        let dir = TempDir::new().unwrap();
        // A record naming some other pid: ours plus one cannot be us.
        let other = DaemonEndpoint {
            host: "127.0.0.1".to_string(),
            port: 8103,
            pid: std::process::id().wrapping_add(1),
            node_name: "node-c".to_string(),
            backend_url: None,
            mesh_port: None,
        };
        std::fs::write(
            DaemonEndpoint::path(dir.path()),
            serde_json::to_string(&other).unwrap(),
        )
        .unwrap();

        DaemonEndpoint::remove(dir.path());
        assert!(
            DaemonEndpoint::path(dir.path()).exists(),
            "a record written by another process must survive"
        );

        // Our own record is still removed.
        write_record(dir.path(), 8103, "node-c");
        DaemonEndpoint::remove(dir.path());
        assert!(!DaemonEndpoint::path(dir.path()).exists());
    }
}
