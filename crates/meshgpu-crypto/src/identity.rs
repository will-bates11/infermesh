use ed25519_dalek::{SigningKey, VerifyingKey};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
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
    /// Generate a new random identity. `rand::rng()` is a thread-local CSPRNG
    /// seeded from OS entropy, which is what rand recommends for cryptographic
    /// key generation.
    pub fn generate() -> Self {
        let signing_key = SigningKey::generate(&mut rand::rng());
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
    ///
    /// On Unix the secret is never world-readable, not even briefly: it is
    /// staged in a sibling temp file created with mode `0o600` (via
    /// `O_CREAT | O_EXCL`) and then atomically renamed into place, instead of
    /// being written with the umask default and chmod-ed afterwards (which
    /// left a race window where the key was readable by other users).
    pub async fn save(&self, path: &Path) -> Result<(), IdentityError> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let bytes = self.signing_key.to_bytes();

        #[cfg(unix)]
        {
            write_private_key_unix(path, &bytes).await?;
        }
        #[cfg(not(unix))]
        {
            // NOTE: Windows does not get an explicit owner-only ACL here yet;
            // the file inherits the parent directory's ACLs (typically
            // owner-restricted under the user profile, but not enforced).
            // Tracked in https://github.com/will-bates11/meshgpu/issues/10.
            tokio::fs::write(path, bytes).await?;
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

/// Write `bytes` to `path` with mode `0o600` and no world-readable window.
///
/// The file is created `O_CREAT | O_EXCL` with mode `0o600` in the target's
/// directory, written, then atomically renamed over `path`. The temp name is
/// per-process so a fresh attempt does not collide with a leftover from a
/// crashed run.
#[cfg(unix)]
async fn write_private_key_unix(path: &Path, bytes: &[u8; 32]) -> Result<(), IdentityError> {
    use tokio::io::AsyncWriteExt;

    let tmp = temp_sibling(path);
    // Clear any stale temp from a previous crashed write so create_new succeeds.
    let _ = tokio::fs::remove_file(&tmp).await;

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .await?;
    // On any failure after the temp exists, try not to leave it behind.
    if let Err(e) = async {
        file.write_all(bytes).await?;
        file.sync_all().await?;
        Ok::<(), std::io::Error>(())
    }
    .await
    {
        drop(file);
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e.into());
    }
    drop(file);

    if let Err(e) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e.into());
    }
    Ok(())
}

/// Build a per-process sibling temp path next to `path` (same directory, so
/// the rename stays on one filesystem and is atomic).
#[cfg(unix)]
fn temp_sibling(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tmp.{}", std::process::id()));
    match path.parent() {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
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

    #[cfg(unix)]
    #[tokio::test]
    async fn save_creates_key_owner_only_and_leaves_no_temp() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("identity.key");
        NodeIdentity::generate().save(&path).await.unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "key must be owner read/write only");

        let leftover_temp = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
        assert!(!leftover_temp, "staging temp file must be cleaned up");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn save_tightens_permissions_when_overwriting_a_loose_key() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("identity.key");
        // Simulate a pre-existing world-readable key (e.g. created before the
        // atomic-permissions fix).
        std::fs::write(&path, [0u8; 32]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let id = NodeIdentity::generate();
        id.save(&path).await.unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "atomic replace must leave the key owner-only"
        );
        let loaded = NodeIdentity::load(&path).unwrap();
        assert_eq!(loaded.public_key_bytes(), id.public_key_bytes());
    }
}
