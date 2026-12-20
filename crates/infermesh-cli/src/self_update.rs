//! `infermesh self-update`: download the latest released binary, verify its
//! Ed25519 signature (and sha256), and replace the running executable in
//! place.
//!
//! The release workflow publishes a raw binary alongside the
//! human-readable tarball for every target triple, plus a detached Ed25519
//! signature (`<asset>.sig`) and a `<asset>.sha256` companion (see
//! `.github/workflows/release.yml`). Self-update grabs the raw binary so it
//! never has to unpack archives, which keeps the dependency surface small.
//!
//! Authenticity vs. integrity: the `.sha256` only proves the bytes survived
//! transit, and it travels through the same release channel as the binary,
//! so anyone able to replace release assets could replace both. The detached
//! signature is the authenticity gate: it is verified against
//! `RELEASE_PUBLIC_KEY_HEX`, a key baked into this binary at build time, so a
//! tampered or attacker-substituted download is rejected before install. A
//! build with no key embedded (a fork that blanks the constant) fails closed
//! rather than installing an unverifiable binary.
//!
//! Replacement strategy is OS-aware:
//!
//!   * Unix: the kernel lets you rename(2) over a running executable. We
//!     download to a temp file in the same directory (so it's on the same
//!     filesystem and rename is atomic), `chmod 0o755`, then rename it
//!     over the current binary. Any process started after the rename gets
//!     the new code; the currently-running one stays on the old inode
//!     until it exits.
//!
//!   * Windows: the OS refuses to overwrite a running .exe. We rename the
//!     current binary to `infermesh.exe.old` (this *is* allowed) then move
//!     the freshly downloaded file to the original path. If that second move
//!     fails we roll the original binary back into place so the user is never
//!     left without a working `infermesh.exe`. The `.old` backup is swept up on
//!     the next launch by `remove_stale_backup_on_startup`.

use anyhow::{Context, Result, anyhow, bail};
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// GitHub repo to fetch releases from. Hard-coded so a malicious
/// `INFERMESH_UPDATE_REPO` env var cannot redirect the update channel.
const UPDATE_REPO: &str = "will-bates11/infermesh";
const USER_AGENT: &str = "infermesh-self-update";

/// Ed25519 public key (64 lowercase hex chars = 32 bytes) that release
/// artifacts are signed with. The private half exists only as the
/// `INFERMESH_RELEASE_SIGNING_KEY` GitHub Actions secret, which the release
/// workflow signs each raw binary with.
///
/// Rotating the key: generate a keypair with
/// `openssl genpkey -algorithm ed25519 -out infermesh-release.pem`, extract the
/// 32-byte public key as hex with
/// `openssl pkey -in infermesh-release.pem -pubout -outform DER | tail -c 32 | xxd -p -c 64`
/// and paste it here, then replace the secret with the new private-key PEM.
/// Binaries built before the rotation only trust the old key, so they cannot
/// self-update to a release signed with the new one and must be reinstalled.
///
/// If this is empty, `self-update` refuses to install anything (fail closed)
/// rather than trusting a binary it cannot authenticate.
const RELEASE_PUBLIC_KEY_HEX: &str =
    "9d2e9cb039c8871e1cd3c94f8641d8fa9590edd3ec9297e750f1b40b01c837bd";

/// Whether `host` is one the updater will download release assets from.
/// GitHub serves the releases API from github.com and redirects asset
/// downloads to `*.githubusercontent.com`, so both must be allowed; anything
/// else (including an `https`→`http` downgrade target) is refused.
fn host_is_allowed(host: &str) -> bool {
    host == "github.com" || host == "api.github.com" || host.ends_with(".githubusercontent.com")
}

/// Reject a download URL that is not https or whose host is not on the
/// allowlist, before any request is made.
fn validate_download_url(url: &str) -> Result<()> {
    let parsed =
        reqwest::Url::parse(url).with_context(|| format!("invalid download URL: {url}"))?;
    if parsed.scheme() != "https" {
        return Err(anyhow!("refusing non-https download URL: {url}"));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("download URL has no host: {url}"))?;
    if host_is_allowed(host) {
        Ok(())
    } else {
        Err(anyhow!("refusing download from untrusted host: {host}"))
    }
}

/// Parse the embedded release public key. Returns an error (fail closed)
/// when no key is configured or it is malformed, so callers never proceed to
/// install an unverifiable binary.
fn release_public_key() -> Result<VerifyingKey> {
    parse_release_public_key(RELEASE_PUBLIC_KEY_HEX)
}

fn parse_release_public_key(hex: &str) -> Result<VerifyingKey> {
    let hex = hex.trim();
    if hex.is_empty() {
        return Err(anyhow!(
            "this build has no release signing key embedded, so self-update cannot verify a \
             download's authenticity. Build from a signed release, or update by reinstalling \
             from source with `cargo install --path crates/infermesh-cli`."
        ));
    }
    let bytes = infermesh_core::trust::hex_decode_32(hex)
        .ok_or_else(|| anyhow!("embedded release public key is not 64 hex chars"))?;
    VerifyingKey::from_bytes(&bytes)
        .map_err(|e| anyhow!("embedded release public key is invalid: {e}"))
}

/// Verify a detached Ed25519 signature over `binary` using the embedded
/// release key.
fn verify_signature(pubkey: &VerifyingKey, binary: &[u8], sig_bytes: &[u8]) -> Result<()> {
    let sig_array: [u8; 64] = sig_bytes.try_into().map_err(|_| {
        anyhow!(
            "release signature is not 64 bytes (got {})",
            sig_bytes.len()
        )
    })?;
    let signature = Signature::from_bytes(&sig_array);
    pubkey
        .verify_strict(binary, &signature)
        .map_err(|_| anyhow!("release signature verification failed"))
}

#[derive(Debug)]
pub struct LatestRelease {
    pub tag: String,
    pub binary_url: String,
    pub sha256_url: String,
    pub sig_url: String,
}

/// Hard-coded mapping from build-time target_os / target_arch to the
/// raw-binary asset name the release workflow uploads. Adding a new
/// target requires updating both the workflow and this table.
fn current_asset_name() -> Result<&'static str> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Ok("infermesh-linux-x86_64")
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        Ok("infermesh-macos-x86_64")
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Ok("infermesh-macos-aarch64")
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Ok("infermesh-windows-x86_64.exe")
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
    )))]
    {
        Err(anyhow!(
            "self-update has no prebuilt binary for this platform; \
             rebuild from source with `cargo install --path crates/infermesh-cli`",
        ))
    }
}

/// Query GitHub's releases API for the latest tag and locate the asset
/// matching the running platform. Returns the resolved download URLs for
/// the binary and its companion sha256 file.
pub async fn fetch_latest_release(http: &reqwest::Client) -> Result<LatestRelease> {
    let asset = current_asset_name()?;
    let url = format!("https://api.github.com/repos/{UPDATE_REPO}/releases/latest");
    let resp = http
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .context("failed to query GitHub releases API")?;
    if !resp.status().is_success() {
        return Err(release_lookup_error(resp.status()));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .context("invalid JSON from releases API")?;
    let tag = body
        .get("tag_name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("release JSON missing tag_name"))?
        .to_string();
    let assets = body
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("release JSON missing assets"))?;

    let binary_url = find_asset_url(assets, asset).ok_or_else(|| {
        anyhow!(
            "no asset named {asset} in release {tag}; \
             release may still be building or this platform is unsupported"
        )
    })?;
    let sha256_url = find_asset_url(assets, &format!("{asset}.sha256"))
        .ok_or_else(|| anyhow!("release {tag} has the binary but no companion .sha256 file"))?;
    let sig_url = find_asset_url(assets, &format!("{asset}.sig")).ok_or_else(|| {
        anyhow!("release {tag} has the binary but no companion .sig signature file")
    })?;

    // Reject any asset URL that is not https on an allowed host before we
    // fetch it (and the redirect policy enforces the same on every hop).
    validate_download_url(&binary_url)?;
    validate_download_url(&sha256_url)?;
    validate_download_url(&sig_url)?;

    Ok(LatestRelease {
        tag,
        binary_url,
        sha256_url,
        sig_url,
    })
}

/// Turn a failed "latest release" lookup into an error that says what the
/// status means. GitHub answers 404 when the repository has no published
/// stable release (pre-releases do not count as "latest"), which is an
/// expected state and not a fault, so it gets its own message instead of a
/// bare status code. A 403 or 429 from the unauthenticated API is almost
/// always the per-address rate limit.
fn release_lookup_error(status: reqwest::StatusCode) -> anyhow::Error {
    match status {
        reqwest::StatusCode::NOT_FOUND => anyhow!(
            "no release has been published yet for {UPDATE_REPO} (GitHub returned 404 for the \
             latest release). There is nothing to update to; rebuild from source to pick up \
             newer code."
        ),
        reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::TOO_MANY_REQUESTS => anyhow!(
            "GitHub refused the release lookup (HTTP {status}), most likely the unauthenticated \
             API rate limit for this address. Try again later."
        ),
        _ => anyhow!("GitHub releases API returned HTTP {status}"),
    }
}

fn find_asset_url(assets: &[serde_json::Value], name: &str) -> Option<String> {
    assets.iter().find_map(|asset| {
        let n = asset.get("name").and_then(|v| v.as_str())?;
        if n == name {
            asset
                .get("browser_download_url")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        } else {
            None
        }
    })
}

/// Compare the cli's own version (the `CARGO_PKG_VERSION` baked in at
/// build time) to a release tag. Treats the leading `v` in tags as
/// optional. Returns true if the tag is strictly newer.
pub fn is_newer_version(running: &str, tag: &str) -> bool {
    // Full semver precedence, including pre-release: per the spec a
    // pre-release (0.2.0-rc1) is *lower* than its release (0.2.0). If either
    // side fails to parse (a malformed release tag) we fail safe and report
    // "not newer" rather than guessing, we never replace the binary on an
    // uncertain comparison.
    match (parse_version(tag), parse_version(running)) {
        (Some(tag), Some(running)) => tag > running,
        _ => false,
    }
}

/// Parse a version string, tolerating a leading `v` and surrounding
/// whitespace. Returns None on anything that is not valid semver.
fn parse_version(s: &str) -> Option<semver::Version> {
    let s = s.trim();
    let s = s.strip_prefix('v').unwrap_or(s);
    semver::Version::parse(s).ok()
}

/// Download `binary_url`, verify its sha256 (transit integrity) and its
/// detached Ed25519 signature (authenticity) against the embedded release
/// key, and return the verified bytes. The expected checksum file uses the
/// `shasum -a 256` format: `<hex>  <filename>\n`; we strip everything after
/// the first whitespace.
pub async fn download_and_verify(
    http: &reqwest::Client,
    release: &LatestRelease,
) -> Result<Vec<u8>> {
    // Resolve the signing key first: if this build cannot verify
    // authenticity, fail before downloading anything.
    let pubkey = release_public_key()?;

    let binary = http
        .get(&release.binary_url)
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .context("failed to download release binary")?
        .error_for_status()
        .context("release binary returned non-success HTTP status")?
        .bytes()
        .await
        .context("failed to read release binary body")?;
    let sha256 = http
        .get(&release.sha256_url)
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .context("failed to download release sha256")?
        .error_for_status()
        .context("release sha256 returned non-success HTTP status")?
        .text()
        .await
        .context("failed to read release sha256 body")?;

    let expected = sha256
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow!("sha256 file is empty"))?
        .to_lowercase();
    if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(anyhow!("sha256 file does not contain a valid hex digest"));
    }

    let mut hasher = Sha256::new();
    hasher.update(&binary);
    let actual = hex_digest(&hasher.finalize());

    if actual != expected {
        return Err(anyhow!(
            "release binary checksum mismatch (expected {expected}, got {actual})"
        ));
    }

    // Authenticity: the detached signature must verify against the key baked
    // into this binary. This is what a compromised release channel cannot
    // forge without the private key.
    let sig = http
        .get(&release.sig_url)
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .context("failed to download release signature")?
        .error_for_status()
        .context("release signature returned non-success HTTP status")?
        .bytes()
        .await
        .context("failed to read release signature body")?;
    verify_signature(&pubkey, &binary, &sig)?;

    Ok(binary.to_vec())
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Replace the currently-running binary at `current_exe` with `new_bytes`.
/// Done atomically on Unix via rename(2); on Windows we rename the
/// running exe out of the way first.
pub fn install_binary(current_exe: &Path, new_bytes: &[u8]) -> Result<()> {
    let parent = current_exe
        .parent()
        .ok_or_else(|| anyhow!("current binary has no parent directory"))?;
    let stem = current_exe
        .file_name()
        .ok_or_else(|| anyhow!("current binary has no filename"))?
        .to_string_lossy()
        .to_string();

    let temp_path: PathBuf = parent.join(format!("{stem}.new"));
    std::fs::write(&temp_path, new_bytes)
        .with_context(|| format!("failed to write {}", temp_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(0o755))
        {
            // Never leave the half-prepared `.new` file lying around.
            let _ = std::fs::remove_file(&temp_path);
            return Err(e).with_context(|| format!("failed to chmod {}", temp_path.display()));
        }
        // rename(2) over a running executable is allowed on Unix, so this is
        // a single atomic step: either the old inode or the new one is at the
        // path, never nothing.
        if let Err(e) = std::fs::rename(&temp_path, current_exe) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(e).with_context(|| format!("failed to install {}", current_exe.display()));
        }
    }

    #[cfg(windows)]
    {
        let old_path: PathBuf = parent.join(format!("{stem}.old"));
        swap_via_backup(current_exe, &old_path, &temp_path)?;
    }

    Ok(())
}

/// Install a freshly written binary on a platform that refuses to overwrite a
/// running executable (Windows). `temp_path` must already hold the new bytes.
///
/// The move is a two-step dance because the destination is locked while the
/// current process runs: first move the running binary aside to `old_path`,
/// then move `temp_path` into its place. The hazard the older code had was
/// that a failure of the *second* move left `current_exe` empty with no
/// recovery. Here, if the install move fails we rename the original binary
/// back so the user always ends up with a working `current_exe`; the only
/// case we cannot fix is when that rollback rename itself fails, which we
/// report explicitly so the user knows the working binary is sitting at
/// `old_path`.
///
/// On success `old_path` is intentionally left behind (the OS may still have
/// the old image mapped); `remove_stale_backup_on_startup` clears it on the
/// next launch. This function is exercised on every platform by the tests but
/// only wired into the install path on Windows.
#[cfg_attr(not(windows), allow(dead_code))]
fn swap_via_backup(current_exe: &Path, old_path: &Path, temp_path: &Path) -> Result<()> {
    // Clear any stale backup from an earlier interrupted update so the move
    // below is not blocked by an existing file.
    let _ = std::fs::remove_file(old_path);

    std::fs::rename(current_exe, old_path).with_context(|| {
        format!(
            "failed to move the current binary aside to {}",
            old_path.display()
        )
    })?;

    match std::fs::rename(temp_path, current_exe) {
        Ok(()) => Ok(()),
        Err(install_err) => {
            // The install move failed and `current_exe` is now empty. Put the
            // original binary back before returning so the user is not left
            // without a working infermesh, and drop the leftover `.new`.
            let rollback = std::fs::rename(old_path, current_exe);
            let _ = std::fs::remove_file(temp_path);
            match rollback {
                Ok(()) => Err(anyhow!(
                    "failed to install the new binary at {current}: {install_err}; \
                     rolled back to the previous version",
                    current = current_exe.display(),
                )),
                Err(rollback_err) => Err(anyhow!(
                    "failed to install the new binary at {current}: {install_err}; \
                     and failed to restore the previous binary from {old}: {rollback_err}. \
                     Your working binary is at {old}; move it back to {current} manually.",
                    current = current_exe.display(),
                    old = old_path.display(),
                )),
            }
        }
    }
}

/// Best-effort removal of the leftover files a self-update can strand next to
/// the executable: `<exe>.old` (the backup a completed Windows swap keeps) and
/// `<exe>.new` (a temp file from an interrupted update on any platform).
///
/// Call this once early in startup. Failures are ignored on purpose: a
/// `.old` may still be locked by a daemon that has not exited yet, in which
/// case the next launch retries. Removing nothing (the common case) is fine.
pub fn remove_stale_backup_on_startup(current_exe: &Path) {
    let (Some(parent), Some(name)) = (current_exe.parent(), current_exe.file_name()) else {
        return;
    };
    let stem = name.to_string_lossy();
    for suffix in ["old", "new"] {
        let candidate = parent.join(format!("{stem}.{suffix}"));
        let _ = std::fs::remove_file(candidate);
    }
}

/// Top-level handler for `infermesh self-update`.
///
/// When `check_only` is true we exit after reporting whether an update
/// is available and never touch the binary.
/// A package manager that owns the running binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedBy {
    Homebrew,
    Scoop,
    Winget,
}

impl ManagedBy {
    fn name(self) -> &'static str {
        match self {
            Self::Homebrew => "Homebrew",
            Self::Scoop => "Scoop",
            Self::Winget => "winget",
        }
    }

    fn upgrade_command(self) -> &'static str {
        match self {
            Self::Homebrew => "brew upgrade infermesh",
            Self::Scoop => "scoop update infermesh",
            // The full identifier: a bare name is a search, and could match
            // another publisher's package.
            Self::Winget => "winget upgrade will-bates11.infermesh",
        }
    }
}

/// Which package manager, if any, installed the binary at `exe`.
///
/// A package manager keeps its own record of what version it installed.
/// Replacing the binary underneath it leaves that record wrong, and its next
/// upgrade or repair then overwrites the newer binary with whatever it
/// believes is current, which may be older. So a binary that lives where a
/// package manager put it is upgraded through that package manager.
///
/// Judged from the path alone: no package manager is run, and the path is
/// treated as text so that a Windows layout can be recognized, and tested,
/// on any platform. Pass the resolved path; Homebrew's `bin` entry is a
/// symlink into its Cellar.
///
/// `~/.cargo/bin` is deliberately not on the list. `cargo install` does not
/// upgrade anything on its own, and it is the documented way to install from
/// a checkout, so refusing there would take self-update away from the people
/// most likely to want it.
pub fn managed_install(exe: &Path) -> Option<ManagedBy> {
    let path = exe
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let has = |name: &str| parts.contains(&name);
    let adjacent = |a: &str, b: &str| parts.windows(2).any(|w| w[0] == a && w[1] == b);

    if has("cellar") || has("homebrew") || has(".linuxbrew") {
        Some(ManagedBy::Homebrew)
    } else if adjacent("scoop", "apps") {
        Some(ManagedBy::Scoop)
    } else if adjacent("winget", "packages") || has("windowsapps") {
        Some(ManagedBy::Winget)
    } else {
        None
    }
}

pub async fn run(check_only: bool) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let current_exe = std::env::current_exe().context("could not locate current executable")?;
    // Resolved, because a package manager's entry on PATH is often a link
    // into the directory that identifies it.
    let resolved_exe = std::fs::canonicalize(&current_exe).unwrap_or_else(|_| current_exe.clone());
    let managed = managed_install(&resolved_exe);
    if let (Some(manager), false) = (managed, check_only) {
        bail!(
            "this binary was installed by {}, so self-update is disabled for it.\n\
             Upgrade with: {}",
            manager.name(),
            manager.upgrade_command()
        );
    }
    let http = reqwest::Client::builder()
        // No total `.timeout()`: a multi-MB binary on a slow link would
        // otherwise deterministically miss a 30s total deadline. Bound the
        // connect phase and the per-read idle gap instead, so a stalled
        // transfer still aborts but a slow-but-steady one completes.
        .connect_timeout(std::time::Duration::from_secs(30))
        .read_timeout(std::time::Duration::from_secs(60))
        // Follow GitHub's release-asset redirects, but never to a non-https
        // URL (downgrade) or an off-allowlist host, and cap the chain.
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("too many redirects");
            }
            if attempt.url().scheme() != "https" {
                return attempt.error("refusing redirect to a non-https URL");
            }
            match attempt.url().host_str() {
                Some(host) if host_is_allowed(host) => attempt.follow(),
                _ => attempt.error("refusing redirect to an untrusted host"),
            }
        }))
        .build()
        .context("failed to build HTTP client")?;
    let release = fetch_latest_release(&http).await?;

    if !is_newer_version(current, &release.tag) {
        println!(
            "infermesh {current} is up to date (latest is {tag})",
            tag = release.tag
        );
        return Ok(());
    }

    if check_only {
        println!("update available: {current} -> {tag}", tag = release.tag,);
        // Checking changes nothing, so it is still worth answering on a
        // managed install; it just cannot be acted on from here.
        if let Some(manager) = managed {
            println!(
                "this binary was installed by {}; upgrade with: {}",
                manager.name(),
                manager.upgrade_command()
            );
        }
        return Ok(());
    }

    println!("downloading infermesh {} ...", release.tag);
    let bytes = download_and_verify(&http, &release).await?;

    install_binary(&current_exe, &bytes)?;

    println!(
        "installed infermesh {tag} at {path}",
        tag = release.tag,
        path = current_exe.display(),
    );
    println!("restart any running daemon to pick up the new binary.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A binary a package manager installed is upgraded through it (#73).
    #[test]
    fn package_manager_installs_are_recognized_by_path() {
        let cases = [
            // Homebrew on Apple silicon, Intel macOS, and Linux.
            (
                "/opt/homebrew/Cellar/infermesh/0.2.0/bin/infermesh",
                ManagedBy::Homebrew,
            ),
            (
                "/usr/local/Cellar/infermesh/0.2.0/bin/infermesh",
                ManagedBy::Homebrew,
            ),
            (
                "/home/linuxbrew/.linuxbrew/Cellar/infermesh/0.2.0/bin/infermesh",
                ManagedBy::Homebrew,
            ),
            (
                r"C:\Users\me\scoop\apps\infermesh\current\infermesh.exe",
                ManagedBy::Scoop,
            ),
            (
                r"C:\Users\me\AppData\Local\Microsoft\WinGet\Packages\infermesh_x\infermesh.exe",
                ManagedBy::Winget,
            ),
            (
                r"C:\Program Files\WindowsApps\infermesh_1.0\infermesh.exe",
                ManagedBy::Winget,
            ),
        ];
        for (path, expected) in cases {
            assert_eq!(managed_install(Path::new(path)), Some(expected), "{path}");
        }
    }

    #[test]
    fn ordinary_installs_can_still_self_update() {
        for path in [
            "/usr/local/bin/infermesh",
            "/home/me/.cargo/bin/infermesh",
            "/home/me/bin/infermesh",
            "/home/me/src/infermesh/target/release/infermesh",
            r"C:\Tools\infermesh.exe",
            // A directory that merely mentions a manager's name is not one of
            // its install locations.
            "/home/me/scoop-notes/infermesh",
            "/srv/apps/scoop/infermesh",
        ] {
            assert_eq!(managed_install(Path::new(path)), None, "{path}");
        }
    }

    #[test]
    fn every_manager_names_a_command_to_run() {
        for manager in [ManagedBy::Homebrew, ManagedBy::Scoop, ManagedBy::Winget] {
            assert!(!manager.name().is_empty());
            assert!(manager.upgrade_command().contains("infermesh"));
        }
    }

    #[test]
    fn is_newer_version_basic() {
        assert!(is_newer_version("0.1.0", "0.1.1"));
        assert!(is_newer_version("0.1.0", "v0.1.1"));
        assert!(is_newer_version("v0.1.0", "0.1.1"));
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.1.0", "1.0.0"));
    }

    #[test]
    fn is_newer_version_rejects_same_or_older() {
        assert!(!is_newer_version("0.1.1", "0.1.1"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("1.0.0", "0.9.9"));
    }

    #[test]
    fn is_newer_version_handles_v_prefix_both_sides() {
        assert!(is_newer_version("v0.1.0", "v0.1.1"));
    }

    #[test]
    fn prerelease_has_lower_precedence_than_its_release() {
        // Running an rc, stable of the same x.y.z ships -> an update is offered.
        assert!(is_newer_version("0.2.0-rc1", "0.2.0"));
        // Running stable, an rc tag must NOT be offered as newer.
        assert!(!is_newer_version("0.2.0", "0.2.0-rc1"));
        // rc2 > rc1; rc1 == rc1.
        assert!(is_newer_version("0.2.0-rc1", "0.2.0-rc2"));
        assert!(!is_newer_version("0.2.0-rc1", "0.2.0-rc1"));
        // A pre-release is still newer than a lower release.
        assert!(is_newer_version("0.1.0", "0.2.0-rc1"));
    }

    #[test]
    fn unparseable_tag_is_never_offered_as_newer() {
        assert!(!is_newer_version("0.1.0", "not-a-version"));
        assert!(!is_newer_version("0.1.0", "v"));
        assert!(!is_newer_version("0.1.0", ""));
    }

    #[test]
    fn hex_digest_matches_known_vector() {
        // "abc" sha256: ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad
        let mut h = Sha256::new();
        h.update(b"abc");
        let s = hex_digest(&h.finalize());
        assert_eq!(
            s,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        );
    }

    #[test]
    fn missing_release_is_reported_as_such_not_as_a_bare_status() {
        let msg = release_lookup_error(reqwest::StatusCode::NOT_FOUND).to_string();
        assert!(msg.contains("no release has been published yet"), "{msg}");
        assert!(msg.contains(UPDATE_REPO), "{msg}");
    }

    #[test]
    fn rate_limit_and_other_failures_keep_their_status() {
        for status in [
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
        ] {
            let msg = release_lookup_error(status).to_string();
            assert!(msg.contains("rate limit"), "{msg}");
            assert!(msg.contains(status.as_str()), "{msg}");
            assert!(!msg.contains("no release has been published"), "{msg}");
        }
        let msg = release_lookup_error(reqwest::StatusCode::BAD_GATEWAY).to_string();
        assert!(msg.contains("502"), "{msg}");
        assert!(!msg.contains("no release has been published"), "{msg}");
    }

    #[test]
    fn find_asset_url_returns_browser_download_url() {
        let assets = serde_json::json!([
            {"name": "other", "browser_download_url": "https://x/other"},
            {"name": "infermesh-linux-x86_64", "browser_download_url": "https://x/lin"},
            {"name": "infermesh-linux-x86_64.sha256", "browser_download_url": "https://x/lin.sha"},
        ]);
        let arr = assets.as_array().unwrap();
        assert_eq!(
            find_asset_url(arr, "infermesh-linux-x86_64").as_deref(),
            Some("https://x/lin"),
        );
        assert_eq!(
            find_asset_url(arr, "infermesh-linux-x86_64.sha256").as_deref(),
            Some("https://x/lin.sha"),
        );
        assert!(find_asset_url(arr, "missing").is_none());
    }

    #[test]
    fn allowed_hosts_cover_github_release_endpoints() {
        assert!(host_is_allowed("github.com"));
        assert!(host_is_allowed("api.github.com"));
        assert!(host_is_allowed("objects.githubusercontent.com"));
        assert!(host_is_allowed("release-assets.githubusercontent.com"));
    }

    #[test]
    fn disallowed_hosts_are_rejected_including_lookalikes() {
        assert!(!host_is_allowed("evil.com"));
        // Suffix/prefix tricks must not slip through the allowlist.
        assert!(!host_is_allowed("github.com.evil.com"));
        assert!(!host_is_allowed("evilgithubusercontent.com"));
        assert!(!host_is_allowed("notgithub.com"));
    }

    #[test]
    fn validate_download_url_accepts_https_github_hosts() {
        assert!(
            validate_download_url("https://github.com/will-bates11/infermesh/releases/x").is_ok()
        );
        assert!(validate_download_url("https://objects.githubusercontent.com/x").is_ok());
    }

    #[test]
    fn validate_download_url_rejects_non_https_and_bad_hosts() {
        // http downgrade
        assert!(validate_download_url("http://github.com/x").is_err());
        // wrong scheme
        assert!(validate_download_url("ftp://github.com/x").is_err());
        // untrusted host
        assert!(validate_download_url("https://evil.com/x").is_err());
        // malformed
        assert!(validate_download_url("not a url").is_err());
    }

    #[test]
    fn release_public_key_fails_closed_when_unconfigured() {
        // A build with the key blanked must refuse rather than admit an
        // unsigned binary, and a malformed key must not be read as "no check".
        assert!(parse_release_public_key("").is_err());
        assert!(parse_release_public_key("   ").is_err());
        assert!(parse_release_public_key("abcd").is_err());
        assert!(parse_release_public_key(&"zz".repeat(32)).is_err());
    }

    #[test]
    fn embedded_release_public_key_is_a_valid_ed25519_key() {
        // A typo in the constant would make every self-update fail, and would
        // only be noticed after a release shipped with it.
        assert_eq!(RELEASE_PUBLIC_KEY_HEX.len(), 64);
        assert!(release_public_key().is_ok());
    }

    #[test]
    fn verify_signature_accepts_a_valid_signature_and_rejects_tampering() {
        use ed25519_dalek::{Signer, SigningKey};

        let signing = SigningKey::from_bytes(&[7u8; 32]);
        let pubkey = signing.verifying_key();
        let binary = b"the released binary bytes";
        let sig = signing.sign(binary).to_bytes();

        assert!(verify_signature(&pubkey, binary, &sig).is_ok());

        // A flipped payload byte must fail verification.
        let mut tampered = binary.to_vec();
        tampered[0] ^= 0x01;
        assert!(verify_signature(&pubkey, &tampered, &sig).is_err());

        // A signature from a different key must fail.
        let other = SigningKey::from_bytes(&[9u8; 32]);
        let other_sig = other.sign(binary).to_bytes();
        assert!(verify_signature(&pubkey, binary, &other_sig).is_err());
    }

    #[test]
    fn verify_signature_rejects_wrong_length_signature() {
        let signing = ed25519_dalek::SigningKey::from_bytes(&[3u8; 32]);
        let pubkey = signing.verifying_key();
        assert!(verify_signature(&pubkey, b"data", &[0u8; 10]).is_err());
    }

    // ---- install / rollback (issue #14) ----
    //
    // These exercise the real replacement paths against files in a temp dir on
    // every platform, so the Windows-specific rollback logic is covered even
    // when the suite runs on Linux/macOS. They never touch a running binary.

    fn scratch_dir(tag: &str) -> PathBuf {
        // A unique-enough dir under the OS temp location without pulling in a
        // temp-dir dependency. Process id plus a caller tag keeps parallel
        // test threads from colliding.
        let dir = std::env::temp_dir().join(format!(
            "infermesh-selfupdate-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    #[test]
    fn install_binary_replaces_contents_with_new_bytes() {
        // The happy path through the public entry point, valid on Unix
        // (atomic rename) and Windows (swap-via-backup) alike.
        let dir = scratch_dir("install-happy");
        let exe = dir.join("infermesh-test-bin");
        std::fs::write(&exe, b"OLD VERSION").unwrap();

        install_binary(&exe, b"NEW VERSION").expect("install should succeed");

        assert_eq!(std::fs::read(&exe).unwrap(), b"NEW VERSION");
        // No stray temp file is left on the success path.
        assert!(!dir.join("infermesh-test-bin.new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn swap_via_backup_installs_and_keeps_backup_on_success() {
        let dir = scratch_dir("swap-happy");
        let exe = dir.join("app.exe");
        let old = dir.join("app.exe.old");
        let temp = dir.join("app.exe.new");
        std::fs::write(&exe, b"OLD").unwrap();
        std::fs::write(&temp, b"NEW").unwrap();

        swap_via_backup(&exe, &old, &temp).expect("swap should succeed");

        assert_eq!(std::fs::read(&exe).unwrap(), b"NEW", "new binary in place");
        assert_eq!(
            std::fs::read(&old).unwrap(),
            b"OLD",
            "previous binary retained as backup for next-start cleanup"
        );
        assert!(!temp.exists(), "temp consumed by the install move");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn swap_via_backup_rolls_back_when_install_move_fails() {
        // Force the second move to fail deterministically on every platform by
        // pointing at a temp source that does not exist: renaming a missing
        // file errors everywhere. The original binary must be restored.
        let dir = scratch_dir("swap-rollback");
        let exe = dir.join("app.exe");
        let old = dir.join("app.exe.old");
        let missing_temp = dir.join("app.exe.new"); // deliberately never created
        std::fs::write(&exe, b"ORIGINAL").unwrap();

        let err = swap_via_backup(&exe, &old, &missing_temp)
            .expect_err("install move must fail when the temp source is missing");

        assert!(
            exe.exists(),
            "current binary must be restored, not left missing"
        );
        assert_eq!(
            std::fs::read(&exe).unwrap(),
            b"ORIGINAL",
            "restored binary must be the original bytes"
        );
        assert!(!old.exists(), "backup consumed by the rollback rename");
        assert!(
            format!("{err:#}").contains("rolled back"),
            "error must report the rollback, got: {err:#}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_stale_backup_on_startup_deletes_old_and_new_only() {
        let dir = scratch_dir("stale-cleanup");
        let exe = dir.join("infermesh.exe");
        let old = dir.join("infermesh.exe.old");
        let new = dir.join("infermesh.exe.new");
        let unrelated = dir.join("keep.txt");
        for p in [&exe, &old, &new, &unrelated] {
            std::fs::write(p, b"x").unwrap();
        }

        remove_stale_backup_on_startup(&exe);

        assert!(exe.exists(), "must not delete the executable itself");
        assert!(unrelated.exists(), "must not delete unrelated files");
        assert!(!old.exists(), "stale .old must be removed");
        assert!(!new.exists(), "stale .new must be removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_stale_backup_on_startup_is_a_noop_when_nothing_to_clean() {
        // Must not panic or error when there are no leftovers (the common case
        // on every normal launch).
        let dir = scratch_dir("stale-noop");
        let exe = dir.join("infermesh.exe");
        std::fs::write(&exe, b"x").unwrap();

        remove_stale_backup_on_startup(&exe);

        assert!(exe.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
