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
