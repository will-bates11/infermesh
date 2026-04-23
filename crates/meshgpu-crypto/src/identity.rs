use ed25519_dalek::{SigningKey, VerifyingKey};
use rand::rngs::OsRng;
use std::path::Path;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum IdentityError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Invalid key data")]
    InvalidKey,
}

/// A node's persistent identity backed by an Ed25519 keypair.
pub struct NodeIdentity {
    signing_key: SigningKey,
}

impl NodeIdentity {
    /// Generate a new random identity.
    pub fn generate() -> Self {
        let signing_key = SigningKey::generate(&mut OsRng);
        Self { signing_key }
    }

    /// Load identity from a file (raw 32-byte secret key).
    pub fn load(path: &Path) -> Result<Self, IdentityError> {
        let bytes = std::fs::read(path)?;
        if bytes.len() != 32 {
            return Err(IdentityError::InvalidKey);
        }
        let key_bytes: [u8; 32] = bytes.try_into().map_err(|_| IdentityError::InvalidKey)?;
        let signing_key = SigningKey::from_bytes(&key_bytes);
        Ok(Self { signing_key })
    }

    /// Save identity to a file (raw 32-byte secret key).
    /// On Unix the file is created with mode 0o600 (owner read/write only).
    pub async fn save(&self, path: &Path) -> Result<(), IdentityError> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(path, self.signing_key.to_bytes()).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await?;
        }
        Ok(())
    }

    /// Get the public verifying key.
    pub fn public_key(&self) -> VerifyingKey {
        self.signing_key.verifying_key()
    }

    /// Get a short fingerprint of the public key (first 8 bytes, base58).
    pub fn fingerprint(&self) -> String {
        let pk_bytes = self.public_key().to_bytes();
        bs58::encode(&pk_bytes[..8]).into_string()
    }

    /// Get the full public key bytes.
    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.public_key().to_bytes()
    }

    /// Get a reference to the signing key (needed for cert generation).
    pub fn signing_key(&self) -> &SigningKey {
        &self.signing_key
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn generate_produces_non_empty_fingerprint() {
        let id = NodeIdentity::generate();
        assert!(!id.fingerprint().is_empty());
    }

    #[test]
    fn public_key_bytes_consistent() {
        let id = NodeIdentity::generate();
        let bytes1 = id.public_key_bytes();
        let bytes2 = id.public_key().to_bytes();
        assert_eq!(bytes1, bytes2);
    }

    #[tokio::test]
    async fn save_and_load_roundtrip() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("identity.key");
        let id = NodeIdentity::generate();
        id.save(&path).await.unwrap();
        let loaded = NodeIdentity::load(&path).unwrap();
        assert_eq!(id.public_key_bytes(), loaded.public_key_bytes());
    }

    #[tokio::test]
    async fn save_creates_parent_directories() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested").join("dir").join("identity.key");
        let id = NodeIdentity::generate();
        id.save(&path).await.unwrap();
        assert!(path.exists());
    }

    #[test]
    fn load_wrong_size_returns_invalid_key() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bad.key");
        std::fs::write(&path, [0u8; 16]).unwrap();
        assert!(matches!(
            NodeIdentity::load(&path),
            Err(IdentityError::InvalidKey)
        ));
    }

    #[test]
    fn load_empty_file_returns_invalid_key() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("empty.key");
        std::fs::write(&path, []).unwrap();
        assert!(matches!(
            NodeIdentity::load(&path),
            Err(IdentityError::InvalidKey)
        ));
    }

    #[test]
    fn load_missing_file_returns_io_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("missing.key");
        assert!(matches!(
            NodeIdentity::load(&path),
            Err(IdentityError::Io(_))
        ));
    }

    #[test]
    fn two_generated_identities_differ() {
        let id1 = NodeIdentity::generate();
        let id2 = NodeIdentity::generate();
        assert_ne!(id1.public_key_bytes(), id2.public_key_bytes());
    }
}
