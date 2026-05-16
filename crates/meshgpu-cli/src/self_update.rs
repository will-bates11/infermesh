//! `meshgpu self-update` — download the latest released binary, verify its
//! sha256, and replace the running executable in place.
//!
//! The release workflow publishes a raw binary alongside the
//! human-readable tarball for every target triple (see
//! `.github/workflows/release.yml`). Self-update grabs the raw binary so
//! it never has to unpack archives, which keeps the dependency surface
//! small.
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
//!     current binary to `meshgpu.old.exe` (this *is* allowed) then move
//!     the freshly downloaded file to the original path. The old copy is
//!     cleaned up on the next launch.

use anyhow::{Context, Result, anyhow};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// GitHub repo to fetch releases from. Hard-coded so a malicious
/// `MESHGPU_UPDATE_REPO` env var cannot redirect the update channel.
const UPDATE_REPO: &str = "will-bates11/meshgpu";
const USER_AGENT: &str = "meshgpu-self-update";

#[derive(Debug)]
pub struct LatestRelease {
    pub tag: String,
    pub binary_url: String,
    pub sha256_url: String,
}

/// Hard-coded mapping from build-time target_os / target_arch to the
/// raw-binary asset name the release workflow uploads. Adding a new
/// target requires updating both the workflow and this table.
fn current_asset_name() -> Result<&'static str> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Ok("meshgpu-linux-x86_64")
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        Ok("meshgpu-macos-x86_64")
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Ok("meshgpu-macos-aarch64")
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Ok("meshgpu-windows-x86_64.exe")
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
             rebuild from source with `cargo install --path crates/meshgpu-cli`",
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
        return Err(anyhow!(
            "GitHub releases API returned HTTP {}",
            resp.status()
        ));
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

    Ok(LatestRelease {
        tag,
        binary_url,
        sha256_url,
    })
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
    let tag = tag.strip_prefix('v').unwrap_or(tag);
    let running = running.strip_prefix('v').unwrap_or(running);
    compare_semver(tag, running) == std::cmp::Ordering::Greater
}

fn compare_semver(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| -> (u64, u64, u64) {
        let mut parts = s.split(['.', '-']).map(|p| p.parse::<u64>().ok());
        let major = parts.next().flatten().unwrap_or(0);
        let minor = parts.next().flatten().unwrap_or(0);
        let patch = parts.next().flatten().unwrap_or(0);
        (major, minor, patch)
    };
    parse(a).cmp(&parse(b))
}

/// Download `binary_url`, verify its sha256 against `sha256_url`, and
/// return the verified bytes. The expected checksum file uses the
/// `shasum -a 256` format: `<hex>  <filename>\n`. We strip everything
/// after the first whitespace.
pub async fn download_and_verify(
    http: &reqwest::Client,
    release: &LatestRelease,
) -> Result<Vec<u8>> {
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
        std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("failed to chmod {}", temp_path.display()))?;
        // rename(2) over a running executable is allowed on Unix.
        std::fs::rename(&temp_path, current_exe)
            .with_context(|| format!("failed to install {}", current_exe.display()))?;
    }

    #[cfg(windows)]
    {
        // Windows won't overwrite a running .exe but it will let us
        // rename it out of the way. The leftover .old.exe is cleaned up
        // on the next start (see remove_stale_backup_on_startup).
        let old_path: PathBuf = parent.join(format!("{stem}.old"));
        let _ = std::fs::remove_file(&old_path);
        std::fs::rename(current_exe, &old_path)
            .with_context(|| format!("failed to rename current exe out of the way"))?;
        std::fs::rename(&temp_path, current_exe)
            .with_context(|| format!("failed to install {}", current_exe.display()))?;
    }

    Ok(())
}

/// Top-level handler for `meshgpu self-update`.
///
/// When `check_only` is true we exit after reporting whether an update
/// is available and never touch the binary.
pub async fn run(check_only: bool) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .context("failed to build HTTP client")?;
    let release = fetch_latest_release(&http).await?;

    if !is_newer_version(current, &release.tag) {
        println!(
            "meshgpu {current} is up to date (latest is {tag})",
            tag = release.tag
        );
        return Ok(());
    }

    if check_only {
        println!("update available: {current} -> {tag}", tag = release.tag,);
        return Ok(());
    }

    println!("downloading meshgpu {} ...", release.tag);
    let bytes = download_and_verify(&http, &release).await?;

    let current_exe = std::env::current_exe().context("could not locate current executable")?;
    install_binary(&current_exe, &bytes)?;

    println!(
        "installed meshgpu {tag} at {path}",
        tag = release.tag,
        path = current_exe.display(),
    );
    println!("restart any running daemon to pick up the new binary.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn find_asset_url_returns_browser_download_url() {
        let assets = serde_json::json!([
            {"name": "other", "browser_download_url": "https://x/other"},
            {"name": "meshgpu-linux-x86_64", "browser_download_url": "https://x/lin"},
            {"name": "meshgpu-linux-x86_64.sha256", "browser_download_url": "https://x/lin.sha"},
        ]);
        let arr = assets.as_array().unwrap();
        assert_eq!(
            find_asset_url(arr, "meshgpu-linux-x86_64").as_deref(),
            Some("https://x/lin"),
        );
        assert_eq!(
            find_asset_url(arr, "meshgpu-linux-x86_64.sha256").as_deref(),
            Some("https://x/lin.sha"),
        );
        assert!(find_asset_url(arr, "missing").is_none());
    }
}
