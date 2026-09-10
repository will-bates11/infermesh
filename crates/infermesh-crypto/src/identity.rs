use ed25519_dalek::{SigningKey, VerifyingKey};
use std::path::{Path, PathBuf};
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
    /// The secret is never readable by anyone but the owner, not even briefly.
    /// It is staged in a sibling temp file that is restricted before a single
    /// secret byte is written, then atomically renamed into place. On Unix the
    /// restriction is mode `0o600` applied at creation via `O_CREAT | O_EXCL`;
    /// on Windows it is an owner-only DACL applied to the still-empty file.
    pub async fn save(&self, path: &Path) -> Result<(), IdentityError> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let bytes = self.signing_key.to_bytes();
        write_private_key(path, &bytes).await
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

/// Write `bytes` to `path` so only the owner can ever read it.
///
/// The file is created `O_CREAT | O_EXCL` in the target's directory, locked
/// down while it is still empty, written, then atomically renamed over `path`.
/// The temp name is per-process so a fresh attempt does not collide with a
/// leftover from a crashed run.
async fn write_private_key(path: &Path, bytes: &[u8; 32]) -> Result<(), IdentityError> {
    use tokio::io::AsyncWriteExt;

    let tmp = temp_sibling(path);
    // Clear any stale temp from a previous crashed write so create_new succeeds.
    let _ = tokio::fs::remove_file(&tmp).await;

    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    // Unix can pin the mode at creation time, so the key is never even briefly
    // world-readable. Windows has no equivalent creation flag, so its ACL is
    // applied just below, while the file is still empty.
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(&tmp).await?;

    #[cfg(windows)]
    if let Err(e) = restrict_to_owner(&tmp) {
        drop(file);
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }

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

/// Restrict `path` so only the current user can read or write it.
///
/// Unix sets mode `0o600`. Windows replaces the file's DACL with a single
/// inheritance-protected entry granting the running token's user full control,
/// so an inherited "Users: read" ACE from the parent directory cannot leave the
/// secret readable.
///
/// `NodeIdentity::save` already writes keys this way. This is public for
/// callers that end up with a second copy of the secret by other means, such as
/// the `identity.key.bak` that `infermesh init --rotate` renames into place: a
/// rename carries the original file's permissions, which on an install that
/// predates this hardening may still be world-readable.
pub fn restrict_to_owner(path: &Path) -> Result<(), IdentityError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(windows)]
    {
        restrict_to_owner_windows(path)?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
    }
    Ok(())
}

/// Replace `path`'s DACL with one owner-only, non-inheritable ACE.
///
/// `PROTECTED_DACL_SECURITY_INFORMATION` detaches the file from the parent
/// directory's inheritable ACEs, so the resulting DACL grants exactly one
/// trustee (this token's user) and nobody else.
#[cfg(windows)]
fn restrict_to_owner_windows(path: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SET_ACCESS, SetEntriesInAclW,
        SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetTokenInformation, NO_INHERITANCE,
        PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SetNamedSecurityInfoW takes a mutable wide, NUL-terminated path.
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();

    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(std::io::Error::last_os_error());
        }

        // Size probe, then read the token's user SID.
        let mut len: u32 = 0;
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut len);
        if len == 0 {
            let e = std::io::Error::last_os_error();
            CloseHandle(token);
            return Err(e);
        }
        let mut buf = vec![0u8; len as usize];
        if GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) == 0 {
            let e = std::io::Error::last_os_error();
            CloseHandle(token);
            return Err(e);
        }
        let sid = (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid;

        let mut ea: EXPLICIT_ACCESS_W = std::mem::zeroed();
        ea.grfAccessPermissions = FILE_ALL_ACCESS;
        ea.grfAccessMode = SET_ACCESS;
        ea.grfInheritance = NO_INHERITANCE;
        ea.Trustee = TRUSTEE_W {
            pMultipleTrustee: ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: sid.cast(),
        };

        let mut acl: *mut ACL = ptr::null_mut();
        let rc = SetEntriesInAclW(1, &ea, ptr::null(), &mut acl);
        CloseHandle(token);
        if rc != ERROR_SUCCESS {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }

        let rc = SetNamedSecurityInfoW(
            wide.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            acl,
            ptr::null_mut(),
        );
        LocalFree(acl.cast());
        if rc != ERROR_SUCCESS {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
    }
    Ok(())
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

    #[cfg(unix)]
    #[test]
    fn restrict_to_owner_tightens_a_loose_file_without_touching_contents() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        // Models the identity.key.bak that `init --rotate` renames into place
        // from a key created before the owner-only write path existed.
        let path = dir.path().join("identity.key.bak");
        std::fs::write(&path, [7u8; 32]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        restrict_to_owner(&path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "backup key must end up owner-only");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            vec![7u8; 32],
            "restricting permissions must not alter the key bytes"
        );
    }

    #[test]
    fn restrict_to_owner_reports_a_missing_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("does-not-exist.key");
        assert!(restrict_to_owner(&path).is_err());
    }
}
