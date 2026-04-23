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
    pub fn save(&self, path: &Path) -> Result<(), IdentityError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(path)?;
            file.write_all(&self.signing_key.to_bytes())?;
        }

        #[cfg(not(unix))]
        std::fs::write(path, self.signing_key.to_bytes())?;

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
