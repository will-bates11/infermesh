use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use thiserror::Error;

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
    pub async fn save(&self, path: &Path) -> Result<(), PeersFileError> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let data = serde_json::to_string_pretty(self)?;
        let tmp_path = path.with_extension("tmp");
        tokio::fs::write(&tmp_path, &data).await?;
        tokio::fs::rename(&tmp_path, path).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use tempfile::TempDir;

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
        let path = PeersFile::default_path(std::path::Path::new("/home/user/.meshgpu"));
        assert!(path.ends_with("peers.json"));
    }
}
