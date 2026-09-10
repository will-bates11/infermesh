use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;

/// Per-process counter that makes each staging temp file name unique, so two
/// concurrent `save` calls in the same process never share a temp path.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Error, Debug)]
pub enum PeersFileError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// A saved peer entry (enough info to reconnect).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedPeer {
    pub addr: SocketAddr,
    pub public_key: [u8; 32],
    pub node_name: String,
}

/// The peers file format.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PeersFile {
    pub peers: Vec<SavedPeer>,
}

impl PeersFile {
    /// Load peers from a JSON file. Returns empty list if file doesn't exist.
    pub async fn load(path: &Path) -> Result<Self, PeersFileError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let data = tokio::fs::read_to_string(path).await?;
        let file: PeersFile = serde_json::from_str(&data)?;
        Ok(file)
    }

    /// Save peers to a JSON file using an atomic write (temp file + rename).
    ///
    /// The staging temp file has a name unique to this process and call
    /// (`<name>.tmp.<pid>.<seq>`), not a fixed `peers.tmp`. A fixed name lets
    /// an out-of-process writer, e.g. the daemon's debounced saver and a
    /// concurrent `infermesh peers remove`, stage to the *same* file and clobber
    /// each other's write, so a partial file could be renamed into place. A
    /// unique name keeps each writer's staging file private; the rename itself
    /// is atomic.
    pub async fn save(&self, path: &Path) -> Result<(), PeersFileError> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let data = serde_json::to_string_pretty(self)?;
        let tmp_path = unique_tmp_path(path);
        if let Err(e) = tokio::fs::write(&tmp_path, &data).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(e.into());
        }
        if let Err(e) = tokio::fs::rename(&tmp_path, path).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(e.into());
        }
        Ok(())
    }

    /// Add a peer (deduplicates by public key).
    pub fn add_peer(&mut self, peer: SavedPeer) {
        self.peers.retain(|p| p.public_key != peer.public_key);
        self.peers.push(peer);
    }

    /// Remove a peer by public key.
    pub fn remove_peer(&mut self, public_key: &[u8; 32]) {
        self.peers.retain(|p| &p.public_key != public_key);
    }

    /// Get the default peers file path for a data directory.
    pub fn default_path(data_dir: &Path) -> PathBuf {
        data_dir.join("peers.json")
    }
}

/// Build a staging temp path next to `path` that is unique to this process
/// (pid) and this call (an atomic sequence). Lives in the same directory as
/// the target so the subsequent rename stays on one filesystem and is atomic.
fn unique_tmp_path(path: &Path) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tmp.{pid}.{seq}"));
    match path.parent() {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use tempfile::TempDir;

    /// An absent file and a damaged one must not look the same to the caller.
    /// Startup relies on this to fail closed: a missing allowlist is a fresh
    /// node, while an unreadable one means the set of trusted peers is
    /// unknown and the node must not proceed as though it were empty.
    #[tokio::test]
    async fn absent_reads_as_empty_but_damaged_is_an_error() {
        let dir = TempDir::new().unwrap();

        let absent = dir.path().join("absent.json");
        let loaded = PeersFile::load(&absent)
            .await
            .expect("absent is not an error");
        assert!(loaded.peers.is_empty());

        for (label, bad) in [
            ("truncated", r#"{"peers": [{"addr": "127.0"#),
            ("not json", "garbage"),
            ("peers not an array", r#"{"peers": "nope"}"#),
        ] {
            let path = dir.path().join(format!("{label}.json"));
            std::fs::write(&path, bad).unwrap();
            assert!(
                PeersFile::load(&path).await.is_err(),
                "{label} must be reported as an error, not read as an empty allowlist"
            );
        }
    }

    fn peer(key_byte: u8, port: u16) -> SavedPeer {
        SavedPeer {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            public_key: [key_byte; 32],
            node_name: format!("node-{key_byte}"),
        }
    }

    #[tokio::test]
    async fn load_missing_returns_empty() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("peers.json");
        let pf = PeersFile::load(&path).await.unwrap();
        assert!(pf.peers.is_empty());
    }

    #[tokio::test]
    async fn save_and_load_roundtrip() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("peers.json");
        let mut pf = PeersFile::default();
        pf.add_peer(peer(1, 9001));
        pf.save(&path).await.unwrap();
        let loaded = PeersFile::load(&path).await.unwrap();
        assert_eq!(loaded.peers.len(), 1);
        assert_eq!(loaded.peers[0].public_key, [1u8; 32]);
    }

    #[tokio::test]
    async fn save_creates_parent_directories() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested").join("peers.json");
        let pf = PeersFile::default();
        pf.save(&path).await.unwrap();
        assert!(path.exists());
    }

    #[test]
    fn add_peer_deduplicates_by_public_key() {
        let mut pf = PeersFile::default();
        pf.add_peer(peer(1, 9001));
        pf.add_peer(peer(1, 9002));
        assert_eq!(pf.peers.len(), 1);
        assert_eq!(pf.peers[0].addr.port(), 9002);
    }

    #[test]
    fn add_peer_distinct_keys_both_kept() {
        let mut pf = PeersFile::default();
        pf.add_peer(peer(1, 9001));
        pf.add_peer(peer(2, 9002));
        assert_eq!(pf.peers.len(), 2);
    }

    #[test]
    fn remove_peer_by_key() {
        let mut pf = PeersFile::default();
        pf.add_peer(peer(1, 9001));
        pf.add_peer(peer(2, 9002));
        pf.remove_peer(&[1u8; 32]);
        assert_eq!(pf.peers.len(), 1);
        assert_eq!(pf.peers[0].public_key, [2u8; 32]);
    }

    #[test]
    fn remove_peer_nonexistent_key_is_noop() {
        let mut pf = PeersFile::default();
        pf.add_peer(peer(1, 9001));
        pf.remove_peer(&[99u8; 32]);
        assert_eq!(pf.peers.len(), 1);
    }

    #[test]
    fn default_path_ends_with_peers_json() {
        let path = PeersFile::default_path(std::path::Path::new("/home/user/.infermesh"));
        assert!(path.ends_with("peers.json"));
    }

    #[test]
    fn unique_tmp_path_is_distinct_and_in_target_dir() {
        let target = Path::new("/data/.infermesh/peers.json");
        let a = unique_tmp_path(target);
        let b = unique_tmp_path(target);
        assert_ne!(a, b, "each call must produce a distinct staging path");
        assert_ne!(a, target.to_path_buf(), "staging path is not the target");
        assert_eq!(
            a.parent(),
            target.parent(),
            "staging file must sit beside the target for an atomic rename",
        );
    }

    #[tokio::test]
    async fn concurrent_saves_never_leave_a_corrupt_file() {
        // With a fixed `peers.tmp`, unsynchronized writers could clobber the
        // staging file and rename a partial one into place. Unique temp names
        // keep each writer's staging file private, so the final file always
        // parses to exactly one complete save.
        let dir = TempDir::new().unwrap();
        let path = std::sync::Arc::new(dir.path().join("peers.json"));
        let mut handles = Vec::new();
        for i in 0..16u8 {
            let path = std::sync::Arc::clone(&path);
            handles.push(tokio::spawn(async move {
                let mut pf = PeersFile::default();
                pf.add_peer(peer(i, 9000 + i as u16));
                pf.save(&path).await.unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let loaded = PeersFile::load(&path).await.unwrap();
        assert_eq!(
            loaded.peers.len(),
            1,
            "final file must be one complete save"
        );

        // No staging temp files should be left behind in the directory.
        let mut leftover = tokio::fs::read_dir(dir.path()).await.unwrap();
        while let Some(entry) = leftover.next_entry().await.unwrap() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.contains(".tmp."), "leftover staging file: {name}");
        }
    }
}
