mod auth;
mod daemon;
mod handlers;
mod model_listing;
mod prom_metrics;
mod proxy;
mod self_update;
mod shutdown;

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use infermesh_core::backend::Backend;
use infermesh_core::backend_ollama::OllamaBackend;
use infermesh_core::backend_openai::OpenAiBackend;
use infermesh_core::capability::ModelCapability;
use infermesh_core::config::Config;
use infermesh_core::ollama_client::OllamaClient;
use model_listing::ModelListing;
// Models subcommand keeps its hand-rolled Ollama path for `infermesh models`
// since that subcommand has its own --ollama-url flag and predates the
// backend trait; it isn't worth special-casing through build_backend.
use auth::AuthState;
use infermesh_crypto::identity::{IdentityError, NodeIdentity};
use infermesh_crypto::invite::InviteData;
use infermesh_net::mesh::Mesh;
use infermesh_net::peers_file::PeersFile;
use proxy::{AppState, RouterConfig};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn default_data_dir() -> PathBuf {
    if let Some(home) = home::home_dir() {
        home.join(".infermesh")
    } else {
        PathBuf::from(".infermesh")
    }
}

#[derive(Parser)]
#[command(
    name = "infermesh",
    about = "InferMesh - Peer-to-peer inference sharing for local AI",
    version
)]
struct Cli {
    /// Data directory (default: ~/.infermesh)
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    /// Enable debug-level log output
    #[arg(long, global = true)]
    debug: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(clap::Subcommand)]
enum Commands {
    /// Initialize a new InferMesh node (generate identity)
    Init {
        /// Display name shown to peers (saved for future starts)
        #[arg(long)]
        name: Option<String>,
        /// Replace the existing identity with a freshly-generated one. The
        /// previous identity.key is renamed to identity.key.bak so an
        /// operator can roll back if rotation was a mistake. All previously
        /// trusting peers will reject the new key until they re-add it.
        #[arg(long, requires = "yes")]
        rotate: bool,
        /// Confirm rotation. Required with --rotate to avoid accidental
        /// identity loss.
        #[arg(long)]
        yes: bool,
    },
    /// Start the InferMesh daemon (proxy + mesh listener)
    Start {
        /// HTTP proxy port (overrides infermesh.toml)
        #[arg(short, long)]
        port: Option<u16>,
        /// HTTP proxy host (overrides infermesh.toml)
        #[arg(long)]
        host: Option<String>,
        /// QUIC mesh port (overrides infermesh.toml [mesh] port)
        #[arg(long)]
        mesh_port: Option<u16>,
        /// Ollama server URL (overrides infermesh.toml)
        #[arg(long)]
        ollama_url: Option<String>,
        /// Connect to a peer on start (invite code)
        #[arg(long)]
        connect: Option<String>,
        /// Reject inbound peers whose key is not already trusted. Use after
        /// the mesh has stabilized to disable trust-on-first-use admission.
        /// New invites cannot be redeemed until --no-tofu is removed.
        #[arg(long)]
        no_tofu: bool,
        /// Accept directory REGISTER and LOOKUP traffic from connected
        /// peers. Off by default. The node still runs as a normal mesh
        /// participant when this is set; this just lets it answer peer
        /// discovery queries. See docs/DEPLOYMENT.md for the topology
        /// this enables.
        #[arg(long)]
        enable_directory: bool,
        /// Register this node with a rendezvous so other peers can find it
        /// by public key and broker hole-punched connections to it. Takes a
        /// direct invite code for the rendezvous (which must be running with
        /// --enable-directory). The node connects to the rendezvous, then
        /// periodically re-registers so its advertised address stays fresh.
        #[arg(long)]
        rendezvous: Option<String>,
        /// Discover and auto-connect to peers on the local network via mDNS.
        /// The node advertises its mesh endpoint and dials any peer it finds
        /// advertising the same, admitting them through the normal trust model
        /// (trust-on-first-use unless --no-tofu). Off by default; intended for
        /// same-LAN "my own machines" setups. See docs/NETWORKING.md.
        #[arg(long)]
        lan_discovery: bool,
    },
    /// Manage invite codes
    Invite {
        #[command(subcommand)]
        action: InviteAction,
    },
    /// Start only the OpenAI-compatible proxy (no mesh)
    Proxy {
        /// HTTP proxy port (overrides infermesh.toml)
        #[arg(short, long)]
        port: Option<u16>,
        /// HTTP proxy host (overrides infermesh.toml)
        #[arg(long)]
        host: Option<String>,
        /// Ollama server URL (overrides infermesh.toml)
        #[arg(long)]
        ollama_url: Option<String>,
    },
    /// List usable models (local, plus mesh models when a daemon is
    /// reachable), or pull one onto a peer
    Models {
        /// Inference backend URL to fall back to when no daemon is reachable
        /// (defaults to `[ollama] url` in the data directory's config).
        #[arg(long)]
        ollama_url: Option<String>,
        /// Emit machine-readable JSON instead of a human-formatted listing.
        #[arg(long)]
        json: bool,
        /// Daemon host to query. Defaults to the address recorded by
        /// `infermesh start` in the data directory, then to `[proxy]` config.
        #[arg(long)]
        host: Option<String>,
        /// Daemon port to query. Defaults as `--host` does.
        #[arg(short, long)]
        port: Option<u16>,
        /// API key to present if the daemon has authentication configured.
        /// Prefer the INFERMESH_API_KEY environment variable: an argument is
        /// visible to other users in the process list and lands in shell
        /// history. With neither, the key in this data directory's
        /// infermesh.toml is used when talking to this directory's own
        /// daemon.
        #[arg(long)]
        api_key: Option<String>,
        /// Skip the daemon and list only what the local backend serves.
        #[arg(long)]
        local_only: bool,
        #[command(subcommand)]
        action: Option<ModelsAction>,
    },
    /// Show mesh status (requires running daemon)
    Status {
        /// Proxy host to query. Defaults to the address recorded by
        /// `infermesh start` in the data directory, then to `[proxy]` config.
        #[arg(long)]
        host: Option<String>,
        /// Proxy port to query. Defaults as `--host` does.
        #[arg(short, long)]
        port: Option<u16>,
        /// API key to present if the daemon has authentication configured.
        /// Prefer the INFERMESH_API_KEY environment variable: an argument is
        /// visible to other users in the process list and lands in shell
        /// history. With neither, the key in this data directory's
        /// infermesh.toml is used when talking to this directory's own
        /// daemon.
        #[arg(long)]
        api_key: Option<String>,
    },
    /// Manage saved peers
    Peers {
        #[command(subcommand)]
        action: PeersAction,
    },
    /// Check that the daemon is answering. Exits 0 if it is, non-zero if
    /// not, and prints nothing on success. Needs no API key. Intended for
    /// container and service health checks.
    Health {
        /// Proxy host to probe. Defaults to the address recorded by
        /// `infermesh start` in the data directory, then to `[proxy]` config.
        #[arg(long)]
        host: Option<String>,
        /// Proxy port to probe. Defaults as `--host` does.
        #[arg(short, long)]
        port: Option<u16>,
    },
    /// Generate shell completions
    Completions {
        /// Shell to generate completions for
        shell: clap_complete::Shell,
    },
    /// Download the latest released binary and replace this one in place.
    /// Verifies the release's published sha256 before installing.
    SelfUpdate {
        /// Report whether an update is available without installing it.
        #[arg(long)]
        check: bool,
    },
    /// Manage per-peer authorization for inbound relay requests
    /// (trust.toml in the data directory).
    Trust {
        #[command(subcommand)]
        action: TrustAction,
    },
}

#[derive(clap::Subcommand)]
enum ModelsAction {
    /// Ask a mesh peer to download/warm a model, streaming its pull progress.
    /// Requires a running local daemon (`infermesh start`) with mesh peers.
    Pull {
        /// Model to provision on the peer (e.g. "qwen2.5-coder").
        model: String,
        /// The node to pull on: its name, its fingerprint, or its full public
        /// key. It may be a connected peer or a node one hop past one. That
        /// node must grant this node the pull permission
        /// (`infermesh trust add <key> --model <pattern> --allow-pull`).
        /// Mutually exclusive with --anywhere.
        #[arg(long, conflicts_with = "anywhere")]
        peer: Option<String>,
        /// Pull on any one connected peer instead of a named one.
        #[arg(long, conflicts_with = "peer")]
        anywhere: bool,
        /// Local daemon host to send the request through. Defaults to the
        /// address recorded by `infermesh start` in the data directory.
        #[arg(long)]
        host: Option<String>,
        /// Local daemon port to send the request through. Defaults as
        /// `--host` does.
        #[arg(short, long)]
        port: Option<u16>,
        /// API key to present if the daemon has authentication configured.
        /// Prefer the INFERMESH_API_KEY environment variable: an argument is
        /// visible to other users in the process list and lands in shell
        /// history. With neither, the key in this data directory's
        /// infermesh.toml is used when talking to this directory's own
        /// daemon.
        #[arg(long)]
        api_key: Option<String>,
    },
}

#[derive(clap::Subcommand)]
enum InviteAction {
    /// Create an invite code for a peer
    Create {
        /// Address the invite tells a peer to dial, as ip:port. Pass this
        /// node's network address for a peer on another machine. Defaults
        /// to 127.0.0.1 on this node's mesh port, which only a node on this
        /// same machine can use. With --via-rendezvous, it is the rendezvous
        /// peer's endpoint instead; the redeemer will look up the actual
        /// target there.
        #[arg(long)]
        addr: Option<String>,
        /// Hours until the invite expires (default: 1). Anyone who captures the
        /// invite before it expires can join the mesh once, so a tight expiry
        /// is the cheapest defense.
        #[arg(long, default_value = "1")]
        expires_hours: u64,
        /// Emit a `mesh3r-` invite. The redeemer connects to the
        /// rendezvous address first, looks up this node's current
        /// reachable address there, then dials the target directly.
        /// Requires the rendezvous peer to be running with --enable-directory.
        #[arg(long)]
        via_rendezvous: bool,
    },
    /// Accept a peer's invite code
    Accept {
        /// The invite code
        code: String,
    },
}

#[derive(clap::Subcommand)]
enum TrustAction {
    /// Print the current trust policy (parsed from trust.toml).
    Show,
    /// List per-peer grants in a compact table.
    List,
    /// Grant a peer access to one or more model patterns. Creates
    /// trust.toml if absent.
    Add {
        /// The peer to grant: its fingerprint or node name as shown by
        /// `peers list`, or its full public key (64 hex chars, from
        /// `peers list --json`). A node name must match exactly one saved
        /// peer.
        peer: String,
        /// Model glob(s): "*" (any), "llama*", "*-instruct", or exact.
        /// May be passed multiple times.
        #[arg(long = "model", num_args = 1.., required = true)]
        models: Vec<String>,
        /// Per-peer requests/minute cap. Omit for unlimited.
        #[arg(long)]
        rate: Option<u32>,
        /// Hours from now until the grant expires. Omit for no expiry.
        #[arg(long)]
        expires_hours: Option<u64>,
        /// Free-form note attached to the grant.
        #[arg(long)]
        note: Option<String>,
        /// Also let the peer ask this node to download the granted models
        /// (`models pull`). A pull writes to this node's disk, so it is never
        /// allowed without this flag, whatever the default policy says.
        #[arg(long)]
        allow_pull: bool,
    },
    /// Deny a peer everything by rewriting their entry to deny-all. The
    /// entry stays and overrides the default; use `trust remove` to delete
    /// it and return the peer to the default instead.
    Revoke {
        /// The peer to revoke: fingerprint, node name, or full public key
        /// (64 hex chars), as for `trust add`.
        peer: String,
    },
    /// Delete a peer's entry, so the peer is judged by the default again.
    /// Undoes both `trust add` and `trust revoke`.
    Remove {
        /// The peer whose entry to delete: fingerprint, node name, or full
        /// public key (64 hex chars), as for `trust add`.
        peer: String,
    },
    /// Switch the default-allow flag. With --deny, peers without an
    /// explicit grant are refused.
    Default {
        /// Allow peers without an explicit grant.
        #[arg(long, conflicts_with = "deny")]
        allow: bool,
        /// Deny peers without an explicit grant.
        #[arg(long, conflicts_with = "allow")]
        deny: bool,
    },
}

#[derive(clap::Subcommand)]
enum PeersAction {
    /// List saved peers
    List {
        /// Emit machine-readable JSON instead of a human-formatted listing.
        #[arg(long)]
        json: bool,
    },
    /// Connect a running daemon to a new peer by invite, without a restart.
    /// The peer is dialed and persisted just like `start --connect`.
    Add {
        /// Invite code from the peer (`infermesh invite create`).
        invite: String,
        /// Local daemon host to send the request through. Defaults to the
        /// address recorded by `infermesh start` in the data directory.
        #[arg(long)]
        host: Option<String>,
        /// Local daemon port to send the request through. Defaults as
        /// `--host` does.
        #[arg(short, long)]
        port: Option<u16>,
        /// API key to present if the daemon has authentication configured.
        /// Prefer the INFERMESH_API_KEY environment variable: an argument is
        /// visible to other users in the process list and lands in shell
        /// history. With neither, the key in this data directory's
        /// infermesh.toml is used when talking to this directory's own
        /// daemon.
        #[arg(long)]
        api_key: Option<String>,
    },
    /// Remove a saved peer by fingerprint (first 8 bytes of public key, base58)
    Remove {
        /// Peer fingerprint to remove
        fingerprint: String,
    },
}

fn data_dir_of(cli: &Cli) -> PathBuf {
    cli.data_dir.clone().unwrap_or_else(default_data_dir)
}

/// Load this node's identity, saying which of the several ways it can fail
/// actually happened.
///
/// Collapsing these into "no identity found" is actively dangerous rather than
/// merely unhelpful. There is no key rotation: every peer pins this public key,
/// so replacing it ends every existing peer relationship. Telling an operator
/// whose key is present but damaged that it is *missing*, and pointing them at
/// `init`, walks them toward `init --rotate` when the right move was probably
/// to restore the file.
fn load_identity(identity_path: &Path) -> Result<NodeIdentity> {
    let path = identity_path.display();
    NodeIdentity::load(identity_path).map_err(|e| match e {
        IdentityError::Io(io) if io.kind() == std::io::ErrorKind::NotFound => {
            anyhow!("no identity found at {path}. Run `infermesh init` first.")
        }
        IdentityError::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied => anyhow!(
            "cannot read the identity at {path}: permission denied. \
             The key must be readable by the user running infermesh."
        ),
        IdentityError::Io(io) => anyhow!("cannot read the identity at {path}: {io}"),
        IdentityError::InvalidKey => anyhow!(
            "the identity at {path} exists but is not a valid key. Do not run \
             `infermesh init --rotate`: that mints a new identity, and because \
             peers pin this public key it would end every existing peer \
             relationship. Restore the file from a backup if you have one."
        ),
    })
}

/// Pools used to derive a deterministic friendly fallback name from the
/// node's public key. Kept short and lower-case so they look natural in logs.
const NAME_ADJECTIVES: &[&str] = &[
    "amber", "azure", "brave", "calm", "cosmic", "crimson", "daring", "eager", "fierce", "glacial",
    "golden", "happy", "humble", "indigo", "jolly", "keen", "lively", "lunar", "merry", "mystic",
    "nimble", "noble", "olive", "polar", "quiet", "rapid", "rustic", "silver", "solar", "stormy",
    "swift", "tidy", "valiant", "vivid", "warm", "witty", "zealous",
];
const NAME_ANIMALS: &[&str] = &[
    "aardvark",
    "badger",
    "bear",
    "beaver",
    "camel",
    "cheetah",
    "cobra",
    "cougar",
    "coyote",
    "dolphin",
    "eagle",
    "falcon",
    "ferret",
    "fox",
    "gazelle",
    "gecko",
    "heron",
    "hippo",
    "ibex",
    "jaguar",
    "koala",
    "lemur",
    "lynx",
    "manta",
    "marmot",
    "moose",
    "newt",
    "octopus",
    "orca",
    "otter",
    "panda",
    "panther",
    "raven",
    "salamander",
    "seal",
    "sloth",
    "stork",
    "tapir",
    "tiger",
    "turtle",
    "viper",
    "walrus",
    "wolf",
];

/// Build a stable two-word identifier from the node's public key so the
/// daemon does not leak a hostname when the operator has not chosen a name.
fn friendly_fallback_name(public_key: &[u8; 32]) -> String {
    let a = NAME_ADJECTIVES[public_key[0] as usize % NAME_ADJECTIVES.len()];
    let n = NAME_ANIMALS[public_key[1] as usize % NAME_ANIMALS.len()];
    format!("{a}-{n}")
}

/// Keep retrying the initial `--connect` peer in the background until it
/// connects once. The health monitor only re-dials peers that connected at
/// least once, so a peer that was down at startup (slow to boot, briefly
/// unreachable, started before this node) would otherwise never be retried and
/// the daemon would run silently degraded. Backoff doubles from 5s to a 5min
/// cap; the task exits as soon as one connection succeeds, after which the
/// health monitor owns reconnection.
fn spawn_connect_retry(mesh: Arc<Mesh>, invite: InviteData, fingerprint: String) {
    tokio::spawn(async move {
        let mut delay = Duration::from_secs(5);
        let max_delay = Duration::from_secs(300);
        loop {
            tokio::time::sleep(delay).await;
            match mesh.connect_to_peer(&invite).await {
                Ok(()) => {
                    tracing::info!(
                        addr = %invite.addr,
                        fingerprint = %fingerprint,
                        "connected to peer on retry",
                    );
                    eprintln!(
                        "Connected to peer at {} (fingerprint {}) after retrying.",
                        invite.addr, fingerprint,
                    );
                    return;
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        addr = %invite.addr,
                        retry_in_secs = delay.as_secs(),
                        "still cannot reach --connect peer; will retry",
                    );
                    delay = (delay * 2).min(max_delay);
                }
            }
        }
    });
}

/// Construct the configured inference backend.
///
/// Resolution rules:
///   * `kind = "ollama"` (or absent): build an [`OllamaBackend`] at the
///     supplied URL.
///   * `kind = "openai"`: build an [`OpenAiBackend`] at the supplied
///     URL, optionally with bearer auth.
///   * `kind = "auto"`: probe well-known local ports in order
///     (Ollama 11434, vLLM 8000, llama.cpp 8081) and use the first one
///     that answers. Falls back to Ollama if nothing answers, so a
///     freshly installed Ollama is still served on first launch.
async fn build_backend(
    kind: &str,
    url: &str,
    api_key: &str,
    timeout_secs: u64,
) -> Result<Arc<dyn Backend>> {
    Ok(match kind {
        "openai" => Arc::new(OpenAiBackend::with_timeout_and_key(
            url,
            timeout_secs,
            api_key,
        )?),
        "auto" => detect_backend(timeout_secs).await?,
        "ollama" => Arc::new(OllamaBackend::with_timeout(url, timeout_secs)?),
        // Config::load fails closed on an unrecognized kind, so this arm is
        // defense in depth for any caller that bypasses it. Warn rather than
        // silently route to ollama with no signal.
        other => {
            tracing::warn!(
                kind = other,
                "unrecognized backend kind, defaulting to ollama"
            );
            Arc::new(OllamaBackend::with_timeout(url, timeout_secs)?)
        }
    })
}

/// TTL (seconds) requested on each rendezvous registration. The directory
/// clamps this to its own ceiling, so requesting the maximum minimizes how
/// often we have to re-register. The granted value is what the refresh loop
/// actually schedules against.
const RENDEZVOUS_TTL_SECONDS: u32 = 3600;

/// How long to wait before re-registering, given the TTL the directory
/// granted. Refresh at two-thirds of the lease so a single missed attempt
/// still leaves a margin before the entry expires; floor at 30s so a small
/// (or zero, on initial failure) TTL does not busy-loop.
fn rendezvous_refresh_secs(granted_ttl: u32) -> u64 {
    ((granted_ttl as u64) * 2 / 3).max(30)
}

/// Keep this node's rendezvous registration alive. Re-registers shortly
/// before the current lease expires; on failure (e.g. the connection is
/// momentarily down while the health monitor reconnects) it retries on the
/// floor interval so it self-heals without operator action.
fn spawn_rendezvous_refresh(
    mesh: Arc<Mesh>,
    rendezvous_key: [u8; 32],
    listen_port: u16,
    initial_ttl: u32,
) {
    tokio::spawn(async move {
        let mut ttl = initial_ttl;
        loop {
            tokio::time::sleep(Duration::from_secs(rendezvous_refresh_secs(ttl))).await;
            match mesh
                .register_with_rendezvous(rendezvous_key, Some(listen_port), RENDEZVOUS_TTL_SECONDS)
                .await
            {
                Ok(granted) => {
                    ttl = granted;
                    tracing::debug!(ttl = granted, "refreshed rendezvous registration");
                }
                Err(e) => {
                    // Retry on the floor interval until the connection is
                    // back; the health monitor re-dials the saved rendezvous.
                    ttl = 0;
                    tracing::warn!(error = %e, "rendezvous re-registration failed; will retry");
                }
            }
        }
    });
}

/// One probe candidate: base URL, factory that builds the backend at
/// that URL, and the path to GET to confirm liveness.
type BackendProbe = (
    &'static str,
    fn(&str, u64) -> Result<Arc<dyn Backend>>,
    &'static str,
);

/// Probe known local backends in priority order. The first one that
/// answers /api/tags or /v1/models within 500ms wins. Order is chosen
/// so an existing Ollama install keeps working without operator action,
/// then vLLM (which sometimes runs locally for testing), then
/// llama-server. Anything else needs an explicit [backend] kind+url.
async fn detect_backend(timeout_secs: u64) -> Result<Arc<dyn Backend>> {
    let candidates: [BackendProbe; 3] = [
        (
            "http://localhost:11434",
            |url, t| Ok(Arc::new(OllamaBackend::with_timeout(url, t)?)),
            "/api/tags",
        ),
        (
            "http://localhost:8000",
            |url, t| Ok(Arc::new(OpenAiBackend::with_timeout(url, t)?)),
            "/v1/models",
        ),
        (
            "http://localhost:8081",
            |url, t| Ok(Arc::new(OpenAiBackend::with_timeout(url, t)?)),
            "/v1/models",
        ),
    ];
    let probe_client = infermesh_core::backend::build_http_client(
        reqwest::Client::builder().timeout(Duration::from_millis(500)),
    )?;
    for (url, build, probe_path) in candidates {
        let probe_url = format!("{url}{probe_path}");
        if probe_client
            .get(&probe_url)
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
        {
            tracing::info!(backend_url = url, "auto-detected local backend");
            return build(url, timeout_secs);
        }
    }
    tracing::warn!(
        "no local backend responded to probe; defaulting to Ollama at http://localhost:11434"
    );
    Ok(Arc::new(OllamaBackend::with_timeout(
        "http://localhost:11434",
        timeout_secs,
    )?))
}

/// Read the saved node name from node_name.txt, falling back to a
/// fingerprint-derived friendly name. If `identity` is None (early CLI
/// paths), falls back to the hostname.
fn resolve_node_name(data_dir: &Path, identity: Option<&NodeIdentity>) -> String {
    let name_file = data_dir.join("node_name.txt");
    if let Ok(name) = std::fs::read_to_string(&name_file) {
        let trimmed = name.trim().to_string();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    if let Some(id) = identity {
        return friendly_fallback_name(&id.public_key_bytes());
    }
    hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

/// Resolves when SIGINT (Ctrl-C) or SIGTERM is received.
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler");

        tokio::select! {
            _ = ctrl_c => {}
            _ = sigterm.recv() => {}
        }
    }

    #[cfg(not(unix))]
    ctrl_c.await;
}

#[tokio::main]
async fn main() {
    // Thin entry point: every operational error is propagated through
    // anyhow::Result and surfaced here with the full context chain. The
    // exit code is 0 on Ok and 1 on Err.
    if let Err(err) = run().await {
        eprintln!("Error: {err:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    // Install rustls crypto provider (ring) explicitly since both ring
    // and aws-lc-rs may be pulled in transitively.
    infermesh_net::transport::crypto_provider()
        .install_default()
        .map_err(|_| anyhow!("failed to install rustls crypto provider"))?;

    let cli = Cli::parse();

    let filter = if cli.debug {
        tracing_subscriber::EnvFilter::new("debug")
    } else {
        // Show INFO logs from every crate in the workspace by default.
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            tracing_subscriber::EnvFilter::new(
                "infermesh=info,infermesh_net=info,infermesh_core=info,infermesh_crypto=info",
            )
        })
    };
    tracing_subscriber::fmt().with_env_filter(filter).init();

    // Sweep up any backup/temp files a previous self-update left next to the
    // executable (notably `<exe>.old` on Windows). Best-effort and cheap, so
    // it runs on every launch regardless of the subcommand.
    if let Ok(exe) = std::env::current_exe() {
        self_update::remove_stale_backup_on_startup(&exe);
    }

    // Compute data_dir before destructuring cli.command to avoid partial-move issues.
    let data_dir = data_dir_of(&cli);
    let identity_path = data_dir.join("identity.key");

    match cli.command {
        Commands::Completions { shell } => {
            use clap::CommandFactory;
            use clap_complete::generate;
            let mut cmd = Cli::command();
            let bin_name = cmd.get_name().to_string();
            generate(shell, &mut cmd, bin_name, &mut std::io::stdout());
        }

        Commands::SelfUpdate { check } => {
            self_update::run(check).await?;
        }

        Commands::Health { host, port } => {
            let config = Config::load(&data_dir).context("failed to load infermesh.toml")?;
            let target =
                daemon::resolve(&data_dir, host, port, &config.proxy.host, config.proxy.port);
            let url = format!("{}/health", target.base_url());
            probe_health(&url, HEALTH_PROBE_TIMEOUT).await?;
        }

        Commands::Init { name, rotate, yes } => {
            if identity_path.exists() {
                if !rotate {
                    let identity = NodeIdentity::load(&identity_path)
                        .with_context(|| "failed to read existing identity")?;
                    eprintln!("Identity already exists at {}", identity_path.display());
                    eprintln!("  Fingerprint: {}", identity.fingerprint());
                    eprintln!();
                    eprintln!(
                        "Pass --rotate --yes to replace it. Every peer that already trusts this"
                    );
                    eprintln!("node will need to re-add the new key.");
                    return Ok(());
                }

                // --rotate requires --yes (enforced by clap requires).
                if !yes {
                    bail!("--rotate also requires --yes to confirm");
                }

                let backup_path = identity_path.with_extension("key.bak");
                std::fs::rename(&identity_path, &backup_path).with_context(|| {
                    format!(
                        "failed to back up existing identity to {}",
                        backup_path.display()
                    )
                })?;
                // A rename carries the original file's permissions, so a key
                // created before the owner-only write path stays loose in the
                // backup. The backup holds a live private key, so tighten it.
                if let Err(e) = infermesh_crypto::identity::restrict_to_owner(&backup_path) {
                    eprintln!(
                        "Warning: could not restrict permissions on {}: {e}",
                        backup_path.display()
                    );
                    eprintln!("  That file holds your previous private key. Restrict it by hand.");
                }
                eprintln!("Previous identity moved to {}", backup_path.display());
            }

            let identity = NodeIdentity::generate();
            std::fs::create_dir_all(&data_dir).with_context(|| {
                format!("failed to create data directory {}", data_dir.display())
            })?;
            identity
                .save(&identity_path)
                .await
                .context("failed to save identity")?;

            // Persist the display name if one was provided.
            if let Some(ref node_name) = name {
                let name_file = data_dir.join("node_name.txt");
                if let Err(e) = std::fs::write(&name_file, node_name.trim()) {
                    eprintln!("Warning: Could not save node name: {e}");
                }
            }

            if rotate {
                eprintln!("Identity rotated.");
            } else {
                eprintln!("InferMesh node initialized!");
            }
            eprintln!("  Data dir: {}", data_dir.display());
            eprintln!("  Fingerprint: {}", identity.fingerprint());
            if let Some(ref node_name) = name {
                eprintln!("  Node name: {node_name}");
            }
            eprintln!();
            if rotate {
                eprintln!(
                    "Existing peers must re-add this node's new fingerprint before they will trust it."
                );
            } else {
                eprintln!("Next: `infermesh start` to begin serving.");
            }
        }

        Commands::Start {
            port,
            host,
            mesh_port,
            ollama_url,
            connect,
            no_tofu,
            enable_directory,
            rendezvous,
            lan_discovery,
        } => {
            let config = Config::load(&data_dir).context("failed to load infermesh.toml")?;

            let port = port.unwrap_or(config.proxy.port);
            let host = host.unwrap_or(config.proxy.host);
            let ollama_url = ollama_url.unwrap_or_else(|| config.ollama.url.clone());
            let mesh_port = mesh_port.unwrap_or(config.mesh.port);
            let peer_timeout = Duration::from_secs(config.timeouts.peer_connect_secs);

            let identity = load_identity(&identity_path)?;
            // Claimed before anything is bound or written, and held until the
            // daemon exits. A second `start` on this directory would be a
            // second node with the same identity.
            let _instance = daemon::InstanceLock::acquire(&data_dir)?;
            eprintln!("Node fingerprint: {}", identity.fingerprint());

            // Resolve the backend kind and URL with the following
            // precedence (highest first):
            //   1. --ollama-url overrides the URL but only when the
            //      backend kind is ollama (it's an Ollama-specific flag).
            //   2. [backend] kind + url from config.
            //   3. Fallback to [ollama] url for the ollama kind.
            let backend_kind = config.backend.kind.clone();
            let backend_url = if backend_kind == "ollama" {
                ollama_url.clone()
            } else {
                config.backend.resolved_url(&config.ollama)
            };
            let backend_key = config.backend.api_key.clone().unwrap_or_default();
            let backend = build_backend(
                &backend_kind,
                &backend_url,
                &backend_key,
                config.timeouts.ollama_request_secs,
            )
            .await?;
            tracing::info!(kind = backend.kind(), "selected inference backend",);

            // Query the backend for local models
            let local_models = match backend.list_models().await {
                Ok(tags) => {
                    let count = tags.models.len();
                    tracing::info!(count, kind = backend.kind(), "connected to backend");
                    let mut caps = Vec::with_capacity(tags.models.len());
                    for m in &tags.models {
                        tracing::debug!(model = %m.name, "local model available");
                        let mut cap = ModelCapability::from_ollama_model(m);
                        // One /api/show per local model at startup fills the
                        // context length (and warms the backend cache) so it
                        // rides the capability exchange to peers.
                        cap.context_length = backend.context_length(&m.name).await;
                        caps.push(cap);
                    }
                    caps
                }
                Err(e) => {
                    tracing::warn!(kind = backend.kind(), error = %e, "cannot reach backend");
                    Vec::new()
                }
            };

            // Resolve node name: saved name file > friendly fallback derived
            // from the public key. The friendly fallback avoids leaking the
            // operator's hostname to peers.
            let node_name = resolve_node_name(&data_dir, Some(&identity));

            // Start mesh
            let mesh_bind: SocketAddr = format!("[::]:{mesh_port}")
                .parse()
                .expect("mesh bind address is valid");
            let accept_any = !no_tofu;
            let score_weights = infermesh_net::metrics::ScoreWeights {
                active_request_penalty_ms: config.mesh.routing.active_request_penalty_ms,
                lifetime_failure_weight: config.mesh.routing.lifetime_failure_weight,
                recent_failure_penalty_ms: config.mesh.routing.recent_failure_penalty_ms,
                cold_model_penalty_ms: config.mesh.routing.cold_model_penalty_ms,
                cpu_only_penalty_ms: config.mesh.routing.cpu_only_penalty_ms,
            };
            // Fail closed on a damaged peer allowlist, the same way a damaged
            // trust.toml already does.
            //
            // `reconnect_saved_peers` treats a load failure as "no saved
            // peers" and carries on. For an allowlist that is the wrong
            // default twice over: every explicitly trusted key is dropped, and
            // because trust-on-first-use is on unless `--no-tofu` is passed,
            // the node then re-admits whoever dials it. The debounced saver
            // would go on to write the resulting empty table over the damaged
            // file, so the only copy of the allowlist is destroyed before
            // anyone reads the warning.
            //
            // An absent file is not an error: that is a fresh node, and
            // `PeersFile::load` already returns an empty set for it. Only a
            // file that exists and cannot be read or parsed stops startup. The
            // value is discarded here; this is a validity check, and the mesh
            // loads the file again when it reconnects.
            {
                let peers_path = PeersFile::default_path(&data_dir);
                PeersFile::load(&peers_path).await.with_context(|| {
                    format!(
                        "failed to load {}. This file is the peer allowlist, so \
                         starting without it would silently drop every peer this \
                         node trusts and fall back to admitting unknown peers. \
                         Repair the file, or delete it to start with no saved \
                         peers and re-add them by invite.",
                        peers_path.display()
                    )
                })?;
            }

            let trust_policy = Arc::new(
                infermesh_core::trust::TrustPolicy::load(&data_dir)
                    .context("failed to load trust.toml")?,
            );
            if !trust_policy.default_allow || !trust_policy.grants.is_empty() {
                eprintln!(
                    "Trust policy loaded: default_allow={}, {} grant(s)",
                    trust_policy.default_allow,
                    trust_policy.grants.len(),
                );
            }
            // Refused rather than clamped: a silently adjusted keep-alive
            // looks honoured, and the operator would be tuning a dead number.
            let transport_timeouts = infermesh_net::transport::TransportTimeouts::from_secs(
                config.timeouts.peer_keepalive_secs,
                config.timeouts.peer_idle_timeout_secs,
            )
            .context("invalid [timeouts] in infermesh.toml")?;

            let mut mesh = Mesh::new(
                identity,
                mesh_bind,
                node_name.clone(),
                Arc::clone(&backend),
                Some(data_dir.clone()),
                accept_any,
                score_weights,
                Some(trust_policy),
                transport_timeouts,
            )
            .await
            .with_context(|| format!("failed to start mesh on {mesh_bind}"))?;
            if no_tofu {
                eprintln!("Trust-on-first-use is DISABLED. Inbound peers must already be trusted.");
            }
            if enable_directory {
                let _registry = mesh.enable_directory();
                eprintln!(
                    "Directory mode ENABLED. Peers may REGISTER and LOOKUP through this node."
                );
            }
            mesh.update_capabilities(local_models).await;

            let mesh = Arc::new(mesh);

            // Saved peers are trusted now and dialed in the background.
            //
            // The dials used to be awaited here, ahead of the HTTP listener.
            // A saved peer that is switched off, which for a mesh of one
            // person's machines is the ordinary case, then held the node's
            // own API closed for the whole connect timeout on every start:
            // no /health, no local inference, connection refused. Nothing
            // below depends on the peers being connected, and the health
            // monitor already retries the ones that are not.
            //
            // Trusting the keys stays synchronous so that a saved peer which
            // dials in during startup is admitted under --no-tofu.
            mesh.trust_saved_peers().await;
            tokio::spawn({
                let mesh = Arc::clone(&mesh);
                async move { mesh.reconnect_saved_peers(peer_timeout).await }
            });

            // Connect to specified peer if --connect provided
            if let Some(invite_code) = connect {
                // A malformed invite is still a startup error. Only the dial
                // moves to the background, for the same reason as above; its
                // outcome is reported whenever it is known.
                let invite = InviteData::decode(&invite_code).context("invalid invite code")?;
                let fingerprint = bs58::encode(&invite.public_key[..8]).into_string();
                let mesh = Arc::clone(&mesh);
                tokio::spawn(async move {
                    match mesh.connect_to_peer(&invite).await {
                        Ok(()) => {
                            tracing::info!(addr = %invite.addr, fingerprint = %fingerprint, "connected to peer");
                            eprintln!(
                                "Connected to peer at {} (fingerprint {})",
                                invite.addr, fingerprint,
                            );
                            eprintln!("Use `infermesh peers remove {fingerprint}` to forget it.");
                        }
                        Err(e) => {
                            // Surface the failure prominently (not just a buried log
                            // line) and keep retrying in the background so the node
                            // self-heals instead of running silently degraded.
                            eprintln!(
                                "WARNING: could not connect to --connect peer at {} (fingerprint {}): {e}",
                                invite.addr, fingerprint,
                            );
                            eprintln!(
                                "  Serving local models and retrying the peer in the background. \
                             Common causes: the peer is not up yet, its address/port is wrong \
                             or firewalled, or the invite has expired.",
                            );
                            spawn_connect_retry(Arc::clone(&mesh), invite, fingerprint);
                        }
                    }
                });
            }

            // Register with a rendezvous if requested, then keep the
            // registration refreshed in the background.
            if let Some(rendezvous_code) = rendezvous {
                let invite = InviteData::decode(&rendezvous_code)
                    .context("invalid rendezvous invite code")?;
                if invite.via_rendezvous {
                    bail!(
                        "--rendezvous expects a direct invite to the rendezvous, \
                         not a rendezvous-brokered (mesh3r-) invite"
                    );
                }
                let rendezvous_key = invite.public_key;
                let fingerprint = bs58::encode(&rendezvous_key[..8]).into_string();

                // Ensure we have an open connection to the rendezvous before
                // registering over it.
                if let Err(e) = mesh.connect_to_peer(&invite).await {
                    tracing::warn!(error = %e, "failed to connect to rendezvous");
                }

                match mesh
                    .register_with_rendezvous(
                        rendezvous_key,
                        Some(mesh_port),
                        RENDEZVOUS_TTL_SECONDS,
                    )
                    .await
                {
                    Ok(ttl) => {
                        eprintln!(
                            "Registered with rendezvous at {} (fingerprint {}); \
                             re-registering every {}s.",
                            invite.addr,
                            fingerprint,
                            rendezvous_refresh_secs(ttl),
                        );
                        spawn_rendezvous_refresh(Arc::clone(&mesh), rendezvous_key, mesh_port, ttl);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "initial rendezvous registration failed");
                        eprintln!(
                            "Could not register with rendezvous {fingerprint} yet; \
                             will keep retrying in the background."
                        );
                        // Seed the refresh loop with a short retry interval so
                        // it self-heals once the connection is established.
                        spawn_rendezvous_refresh(Arc::clone(&mesh), rendezvous_key, mesh_port, 0);
                    }
                }
            }

            // Opt-in LAN discovery. Keep the handle alive for the daemon's
            // lifetime; dropping it stops advertising and browsing.
            let _lan_discovery = if lan_discovery {
                match infermesh_net::lan::start(Arc::clone(&mesh), mesh_port, &node_name) {
                    Ok(handle) => {
                        eprintln!(
                            "LAN discovery ENABLED. Advertising on mDNS and auto-connecting to \
                             peers found on this network (admitted per the trust model)."
                        );
                        Some(handle)
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "failed to start LAN discovery");
                        eprintln!("Warning: could not start LAN discovery: {e}");
                        None
                    }
                }
            } else {
                None
            };

            // Spawn background tasks and keep their JoinHandles for supervision.
            let mesh_listener = Arc::clone(&mesh);
            let listener_handle = tokio::spawn(async move {
                mesh_listener.accept_connections().await;
            });

            let mesh_health = Arc::clone(&mesh);
            let health_handle = tokio::spawn(async move {
                infermesh_net::health::run_health_monitor(mesh_health, Duration::from_secs(30))
                    .await;
            });

            // Keep the advertised model list in step with the backend. Without
            // this a node reads its models once at startup and never again, so
            // a model pulled onto it later stays invisible to every peer for
            // the life of the connection.
            let mesh_caps = Arc::clone(&mesh);
            let caps_backend = Arc::clone(&backend);
            let caps_interval = Duration::from_secs(config.timeouts.capability_refresh_secs);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(caps_interval).await;
                    let models = match caps_backend.list_models().await {
                        Ok(tags) => tags
                            .models
                            .iter()
                            .map(ModelCapability::from_ollama_model)
                            .collect(),
                        // A backend blip should not retract our advertised
                        // models; keep the last known list and retry next tick.
                        Err(e) => {
                            tracing::debug!(error = %e, "capability refresh: backend unreachable");
                            continue;
                        }
                    };
                    mesh_caps.update_capabilities(models).await;
                    // Which models are resident, and how much of each is on an
                    // accelerator. Refreshed on the same tick because residency
                    // changes on its own as models load on demand and expire,
                    // so it goes stale without being asked for again. None when
                    // the backend cannot report it, which peers read as no
                    // information rather than as an empty backend.
                    mesh_caps
                        .update_resources(caps_backend.loaded_models().await)
                        .await;
                    // Covers our own models changing, our residency changing,
                    // and our reachable set changing because the peer set moved
                    // underneath us.
                    if mesh_caps.broadcast_capabilities_if_changed().await {
                        tracing::info!("advertisement changed; pushed to peers");
                    }
                }
            });

            // Pick up trust.toml edits made outside this process. `infermesh
            // trust` writes the file and reports success, but the daemon used
            // to keep the policy it read at startup, so a revoked peer went on
            // being served while the operator believed it was cut off.
            let mesh_trust = Arc::clone(&mesh);
            tokio::spawn(async move {
                let mut last_seen: Option<SystemTime> = None;
                // Prime from the current file so the policy loaded at startup
                // is not immediately re-read and re-logged.
                mesh_trust.reload_trust_policy_if_changed(&mut last_seen);
                let mut ticker =
                    tokio::time::interval(infermesh_net::mesh::TRUST_POLICY_RELOAD_INTERVAL);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    if let Some(policy) = mesh_trust.reload_trust_policy_if_changed(&mut last_seen)
                    {
                        tracing::info!(
                            default_allow = policy.default_allow,
                            grants = policy.grants.len(),
                            "trust.toml changed on disk; policy reloaded"
                        );
                        // A peer is only told about models it may use, so a
                        // changed policy changes what peers should hear.
                        mesh_trust.broadcast_capabilities_if_changed().await;
                    }
                }
            });

            // Periodically reconcile the trusted-key set against peers.json so
            // `infermesh peers remove` and `--no-tofu` take effect without a
            // daemon restart, and the set stays bounded over time.
            mesh.spawn_trusted_keys_reconciler();

            tracing::info!(
                port = mesh_port,
                "mesh listening on all interfaces, IPv4 and IPv6"
            );

            // Start HTTP proxy with mesh-aware state
            let auth = Arc::new(AuthState::from_config(&config.auth));
            let auth_enabled = auth.is_enabled();
            announce_auth(&auth);
            announce_metrics_exposure(&config.metrics, auth_enabled, &host);
            let node_name_record = node_name.clone();
            let state = AppState {
                backend: Arc::clone(&backend),
                mesh: Some(Arc::clone(&mesh)),
                auth,
                node_name,
            };
            let router_config = RouterConfig {
                allowed_origins: config.cors.allowed_origins.clone(),
                metrics_require_auth: config.metrics.requires_auth(auth_enabled),
            };
            let app = proxy::create_router_with_config(state, router_config);
            let addr = format!("{host}:{port}");

            tracing::info!(url = %format!("http://{addr}/v1"), "proxy listening");
            eprintln!("Generate an invite: infermesh invite create");

            let listener = tokio::net::TcpListener::bind(&addr)
                .await
                .with_context(|| format!("failed to bind {addr}"))?;

            // Record where we are listening so `infermesh --data-dir <dir>
            // status` and `models` can find this node instead of guessing at
            // the default port. Written after the bind succeeds so the record
            // never names an address nothing is serving. Failing to write it
            // costs those commands their shortcut but should not stop a daemon
            // that is otherwise up.
            if let Err(e) = daemon::DaemonEndpoint::write(
                &data_dir,
                &host,
                port,
                &node_name_record,
                &backend_url,
                Some(mesh_port),
            ) {
                tracing::warn!(
                    error = %e,
                    "could not record the daemon endpoint; `status` and `models` \
                     will fall back to the configured proxy address"
                );
            }

            let drain_for = Duration::from_secs(config.timeouts.shutdown_drain_secs);
            let (stop_accepting, stopped) = tokio::sync::oneshot::channel::<()>();
            let mut serve_handle = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = stopped.await;
                    })
                    .await
            });
            let mut listener_handle = listener_handle;
            let mut health_handle = health_handle;

            // Wait for shutdown signal or for any task to exit unexpectedly.
            let asked_to_stop = tokio::select! {
                result = &mut serve_handle => {
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => tracing::error!(error = %e, "server error"),
                        Err(e) => tracing::error!("Server task panicked: {e}"),
                    }
                    false
                }
                _ = shutdown_signal() => {
                    tracing::info!("received shutdown signal");
                    true
                }
                result = &mut listener_handle => {
                    match result {
                        Ok(()) => tracing::info!("Mesh listener exited"),
                        Err(e) => tracing::error!("Mesh listener panicked: {e}"),
                    }
                    false
                }
                result = &mut health_handle => {
                    match result {
                        Ok(()) => tracing::info!("Health monitor exited"),
                        Err(e) => tracing::error!("Health monitor panicked: {e}"),
                    }
                    false
                }
            };

            if asked_to_stop {
                // Peers first: an advertisement saying we are not accepting
                // requests moves them to another node before they have to
                // see one fail here.
                mesh.begin_drain().await;
                let _ = stop_accepting.send(());
                drain(serve_handle, Some(&mesh), drain_for).await;
            }

            // Persist peers before exit so they are available on next start.
            mesh.save_peers().await;
            // Best effort: a daemon that is killed outright leaves the record
            // behind, which is why readers treat it as a hint and say so when
            // the address does not answer.
            daemon::DaemonEndpoint::remove(&data_dir);
        }

        Commands::Invite { action } => match action {
            InviteAction::Create {
                addr,
                expires_hours,
                via_rendezvous,
            } => {
                let identity = load_identity(&identity_path)?;

                let advertise_addr = match addr.as_deref() {
                    Some(raw) => parse_advertise_addr(raw)?,
                    None => {
                        let config =
                            Config::load(&data_dir).context("failed to load infermesh.toml")?;
                        let running = daemon::DaemonEndpoint::load(&data_dir);
                        default_advertise_addr(
                            running.as_ref().and_then(|d| d.mesh_port),
                            config.mesh.port,
                        )
                    }
                };

                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let expires_at = infermesh_crypto::invite::expiry_from_hours(now, expires_hours)
                    .context("invalid --expires-hours")?;
                let invite = InviteData {
                    addr: advertise_addr,
                    public_key: identity.public_key_bytes(),
                    expires_at: Some(expires_at),
                    via_rendezvous,
                };

                let code = invite.encode().context("failed to encode invite")?;
                // Only the code goes to stdout, so `INVITE=$(infermesh invite
                // create)` keeps working. What it says goes to stderr, where
                // the operator sees it before pasting the code elsewhere.
                if let Some(warning) = local_only_warning(advertise_addr, outbound_ip()) {
                    eprintln!("{warning}");
                } else {
                    eprintln!("Invite advertises {advertise_addr}.");
                }
                println!("{code}");
            }
            InviteAction::Accept { code } => {
                let identity = load_identity(&identity_path)?;

                let invite = InviteData::decode(&code).context("invalid invite code")?;

                eprintln!("Connecting to peer at {}...", invite.addr);

                // Temporary mesh to do the connection test
                let mesh_bind: SocketAddr = "[::]:0".parse().expect("[::]:0 is a valid address");
                let node_name = resolve_node_name(&data_dir, Some(&identity));

                // The accept subcommand is a one-shot connection test;
                // we won't serve relay requests, so a default Ollama
                // backend is harmless even if Ollama isn't running.
                let test_backend: Arc<dyn Backend> =
                    Arc::new(OllamaBackend::new("http://localhost:11434")?);
                let mesh = Mesh::new(
                    identity,
                    mesh_bind,
                    node_name,
                    test_backend,
                    None,
                    // accept-only-self test client; no inbound peers expected.
                    false,
                    infermesh_net::metrics::ScoreWeights::default(),
                    None,
                    infermesh_net::transport::TransportTimeouts::default(),
                )
                .await
                .context("failed to create mesh endpoint")?;
                let mesh = Arc::new(mesh);

                let fingerprint = bs58::encode(&invite.public_key[..8]).into_string();
                mesh.connect_to_peer(&invite)
                    .await
                    .context("failed to connect to peer")?;

                eprintln!("Connected to peer (fingerprint {fingerprint}).");
                eprintln!("Peer capabilities:");
                for (name, peer_name) in mesh.all_mesh_models().await {
                    eprintln!("  {} (from {})", name, peer_name);
                }
                eprintln!();
                eprintln!("Note: This was a one-shot connection test.");
                eprintln!("To stay connected, use `infermesh start` and connect will persist.");
            }
        },

        Commands::Proxy {
            port,
            host,
            ollama_url,
        } => {
            let config = Config::load(&data_dir).context("failed to load infermesh.toml")?;

            let port = port.unwrap_or(config.proxy.port);
            let host = host.unwrap_or(config.proxy.host);
            let ollama_url = ollama_url.unwrap_or_else(|| config.ollama.url.clone());
            // The proxy records itself in daemon.json like `start` does, so it
            // claims the directory the same way. A directory that does not
            // exist has no record and no state to protect, and `proxy` does
            // not need one, so that case runs unlocked as it always has.
            let _instance = if data_dir.is_dir() {
                Some(daemon::InstanceLock::acquire(&data_dir)?)
            } else {
                None
            };
            // Proxy mode has no mesh, but the identity is still consulted for
            // the friendly fallback name if node_name.txt is absent.
            let identity_for_name = NodeIdentity::load(&identity_path).ok();
            let node_name = resolve_node_name(&data_dir, identity_for_name.as_ref());

            let backend_kind = config.backend.kind.clone();
            let backend_url = if backend_kind == "ollama" {
                ollama_url.clone()
            } else {
                config.backend.resolved_url(&config.ollama)
            };
            let backend_key = config.backend.api_key.clone().unwrap_or_default();
            let backend = build_backend(
                &backend_kind,
                &backend_url,
                &backend_key,
                config.timeouts.ollama_request_secs,
            )
            .await?;
            match backend.list_models().await {
                Ok(tags) => {
                    let count = tags.models.len();
                    eprintln!("Connected to {} backend ({count} models)", backend.kind());
                }
                Err(e) => {
                    tracing::warn!(kind = backend.kind(), error = %e, "cannot reach backend");
                }
            }

            let auth = Arc::new(AuthState::from_config(&config.auth));
            let auth_enabled = auth.is_enabled();
            announce_auth(&auth);
            announce_metrics_exposure(&config.metrics, auth_enabled, &host);
            let node_name_record = node_name.clone();
            let state = AppState {
                backend,
                mesh: None,
                auth,
                node_name,
            };
            let router_config = RouterConfig {
                allowed_origins: config.cors.allowed_origins.clone(),
                metrics_require_auth: config.metrics.requires_auth(auth_enabled),
            };
            let app = proxy::create_router_with_config(state, router_config);
            let addr = format!("{host}:{port}");
            tracing::info!(url = %format!("http://{addr}/v1"), "proxy listening");

            let listener = tokio::net::TcpListener::bind(&addr)
                .await
                .with_context(|| format!("failed to bind {addr}"))?;

            // Recorded for the same reason `start` records it: this serves
            // `/v1/status` too, so `--data-dir` should find it rather than
            // whatever holds the default port.
            if let Err(e) = daemon::DaemonEndpoint::write(
                &data_dir,
                &host,
                port,
                &node_name_record,
                &backend_url,
                None,
            ) {
                tracing::warn!(
                    error = %e,
                    "could not record the proxy endpoint; `status` and `models` \
                     will fall back to the configured proxy address"
                );
            }

            let drain_for = Duration::from_secs(config.timeouts.shutdown_drain_secs);
            let (stop_accepting, stopped) = tokio::sync::oneshot::channel::<()>();
            let mut serve_handle = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = stopped.await;
                    })
                    .await
            });

            let asked_to_stop = tokio::select! {
                result = &mut serve_handle => {
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => tracing::error!(error = %e, "server error"),
                        Err(e) => tracing::error!("Server task panicked: {e}"),
                    }
                    false
                }
                _ = shutdown_signal() => {
                    tracing::info!("received shutdown signal");
                    true
                }
            };
            if asked_to_stop {
                let _ = stop_accepting.send(());
                drain(serve_handle, None, drain_for).await;
            }
            daemon::DaemonEndpoint::remove(&data_dir);
        }

        Commands::Models {
            action:
                Some(ModelsAction::Pull {
                    model,
                    peer,
                    anywhere,
                    host,
                    port,
                    api_key,
                }),
            ..
        } => {
            let config = Config::load(&data_dir).context("failed to load infermesh.toml")?;
            let target =
                daemon::resolve(&data_dir, host, port, &config.proxy.host, config.proxy.port);
            let api_key = cli_api_key(api_key, &target, &config.auth);
            if let Some(note) = target.note() {
                eprintln!("{note}");
            }
            pull_model_on_peer(
                &model,
                peer.as_deref(),
                anywhere,
                &target,
                api_key.as_deref(),
            )
            .await?;
        }
        Commands::Models {
            ollama_url,
            json,
            host,
            port,
            api_key,
            local_only,
            action: None,
        } => {
            let config = Config::load(&data_dir).context("failed to load infermesh.toml")?;
            let target =
                daemon::resolve(&data_dir, host, port, &config.proxy.host, config.proxy.port);
            let api_key = cli_api_key(api_key, &target, &config.auth);

            // The daemon is the only component that knows the mesh half of the
            // catalogue, so it is asked first. The backend is the fallback, not
            // the primary: it can only ever answer "what does this one machine
            // serve", which is the answer that used to be presented as the
            // whole picture.
            let mut listing = None;
            if !local_only {
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(config.timeouts.status_cli_secs))
                    .build()
                    .context("failed to build HTTP client")?;
                match fetch_daemon_status(&client, &target, api_key.as_deref()).await {
                    Ok(status) => {
                        warn_if_a_different_node_answered(&data_dir, &target, &status);
                        listing = Some(ModelListing::from_status(&status, &target.base_url()))
                    }
                    Err(e) => {
                        // Say why the mesh half is missing before printing a
                        // local-only answer, so nobody reads the short list as
                        // the full one.
                        eprintln!("Note: {e}");
                        if matches!(e, DaemonQueryError::Unreachable(_)) {
                            eprintln!("      {}", target.failure_hint());
                        }
                        eprintln!("      Showing local backend models only.");
                    }
                }
            }

            // Which backend describes the node this command is about. An
            // explicit --ollama-url is the operator naming one. Failing that,
            // the backend the directory's own daemon recorded, which is the
            // only one guaranteed to belong to the node being asked about; on
            // a host running several nodes, this command's [ollama] config
            // points at somebody else's. That last case is a guess, so it is
            // usable as a listing of last resort but not as a source of detail
            // to attach to another node's models.
            let (backend_url, backend_describes_this_node) = match ollama_url {
                Some(url) => (url, true),
                None => match target.backend_url.clone() {
                    Some(url) => (url, true),
                    None => (config.ollama.url.clone(), false),
                },
            };

            let listing = match listing {
                Some(mut from_daemon) => {
                    // `/v1/status` reports model names only, so the parameter
                    // size and quantization the old local-only output printed
                    // have to be recovered from a backend.
                    if backend_describes_this_node
                        && let Ok(client) = OllamaClient::new(&backend_url)
                        && let Ok(tags) = client.list_models().await
                    {
                        from_daemon.enrich_from_backend(&tags);
                    }
                    from_daemon
                }
                None => {
                    let client = OllamaClient::new(&backend_url)?;
                    match client.list_models().await {
                        Ok(tags) => ModelListing::from_backend(&tags, &backend_url),
                        Err(e) => {
                            eprintln!(
                                "Error: cannot reach the inference backend at {backend_url}: {e}"
                            );
                            if local_only {
                                bail!("no model source available");
                            }
                            bail!(
                                "no model source available: neither the daemon at {} nor the \
                                 backend at {backend_url} answered",
                                target.base_url()
                            );
                        }
                    }
                }
            };

            if json {
                println!("{}", listing.to_json()?);
            } else {
                listing.print();
            }
        }

        Commands::Status {
            host,
            port,
            api_key,
        } => {
            let config = Config::load(&data_dir).context("failed to load infermesh.toml")?;
            let target =
                daemon::resolve(&data_dir, host, port, &config.proxy.host, config.proxy.port);
            let api_key = cli_api_key(api_key, &target, &config.auth);
            if let Some(note) = target.note() {
                eprintln!("{note}");
            }
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(config.timeouts.status_cli_secs))
                .build()
                .context("failed to build HTTP client")?;
            let status = fetch_daemon_status(&client, &target, api_key.as_deref())
                .await
                .map_err(|e| match e {
                    DaemonQueryError::Unreachable(source) => anyhow!(source).context(format!(
                        "cannot reach InferMesh daemon at {}. {}",
                        target.base_url(),
                        target.failure_hint()
                    )),
                    other => anyhow!(other),
                })?;
            warn_if_a_different_node_answered(&data_dir, &target, &status);
            let s = serde_json::to_string_pretty(&status).context("failed to format response")?;
            println!("{s}");
        }

        Commands::Peers { action } => {
            let peers_path = PeersFile::default_path(&data_dir);
            match action {
                PeersAction::List { json } => {
                    let file = PeersFile::load(&peers_path).await.unwrap_or_default();
                    // Saved peers come from the file and need no daemon. What
                    // lies past each peer is only known to a running daemon,
                    // so that part is added when one answers and left out
                    // otherwise.
                    let neighbors = running_daemon_neighbors(&data_dir).await;
                    if json {
                        let entries: Vec<_> = file
                            .peers
                            .iter()
                            .map(|peer| {
                                let fp = bs58::encode(&peer.public_key[..8]).into_string();
                                let mut entry = serde_json::json!({
                                    "fingerprint": fp,
                                    "node_name": peer.node_name,
                                    "addr": peer.addr.to_string(),
                                    // The form trust.toml stores. The trust
                                    // commands accept the fingerprint too,
                                    // but a script writing the file directly
                                    // needs this.
                                    "public_key": infermesh_core::trust::hex_encode_32(&peer.public_key),
                                });
                                if let Some(map) = &neighbors {
                                    entry["neighbors"] = serde_json::Value::Array(
                                        map.get(&fp).cloned().unwrap_or_default(),
                                    );
                                }
                                entry
                            })
                            .collect();
                        let s = serde_json::to_string_pretty(&serde_json::json!({
                            "peers": entries,
                        }))
                        .context("failed to serialize peers")?;
                        println!("{s}");
                    } else if file.peers.is_empty() {
                        println!("No saved peers.");
                    } else {
                        println!("Saved peers ({}):", file.peers.len());
                        for peer in &file.peers {
                            let fp = bs58::encode(&peer.public_key[..8]).into_string();
                            println!("  {} -- {} ({})", fp, peer.node_name, peer.addr);
                            for line in neighbors
                                .as_ref()
                                .and_then(|map| map.get(&fp))
                                .map(|list| neighbor_lines(list, &peer.node_name))
                                .unwrap_or_default()
                            {
                                println!("{line}");
                            }
                        }
                        if neighbors.is_none() {
                            println!(
                                "Nodes reachable through these peers are not shown: no running \
                                 daemon answered with an admin view."
                            );
                        }
                    }
                }
                PeersAction::Add {
                    invite,
                    host,
                    port,
                    api_key,
                } => {
                    let config =
                        Config::load(&data_dir).context("failed to load infermesh.toml")?;
                    let target = daemon::resolve(
                        &data_dir,
                        host,
                        port,
                        &config.proxy.host,
                        config.proxy.port,
                    );
                    let api_key = cli_api_key(api_key, &target, &config.auth);
                    if let Some(note) = target.note() {
                        eprintln!("{note}");
                    }
                    add_peer_at_runtime(&invite, &target, api_key.as_deref()).await?;
                }
                PeersAction::Remove { fingerprint } => {
                    let mut file = PeersFile::load(&peers_path).await.unwrap_or_default();
                    let before = file.peers.len();
                    file.peers
                        .retain(|p| bs58::encode(&p.public_key[..8]).into_string() != fingerprint);
                    if file.peers.len() == before {
                        bail!("no peer found with fingerprint '{fingerprint}'");
                    }
                    file.save(&peers_path)
                        .await
                        .context("failed to save peers file")?;
                    println!("Removed peer with fingerprint '{fingerprint}'.");
                }
            }
        }
        Commands::Trust { action } => {
            run_trust(&data_dir, action)?;
        }
    }

    Ok(())
}

/// Tell a running daemon to connect to a new peer by invite, without a
/// restart. Sends the invite to the daemon's `POST /v1/peers`, which dials
/// and persists the peer.
/// Why a `/v1/status` query did not produce an answer. Kept separate from a
/// flat error string because `models` treats the three cases differently: it
/// falls back to the backend when there is no daemon, but a daemon that
/// answered 401 is a daemon the operator meant to reach and should be told
/// about by name.
#[derive(Debug, thiserror::Error)]
enum DaemonQueryError {
    #[error("no daemon answered")]
    Unreachable(#[source] reqwest::Error),
    #[error(
        "the daemon at {url} did not accept an API key, or none was presented. Set \
         INFERMESH_API_KEY or pass --api-key. With neither, the key in this data \
         directory's infermesh.toml is used, but only for this directory's own daemon, \
         not for a --host or --port you chose."
    )]
    Unauthorized { url: String },
    #[error("daemon at {url} returned HTTP {status}")]
    Http {
        url: String,
        status: reqwest::StatusCode,
    },
    #[error("daemon at {url} returned a response that is not valid status JSON")]
    Malformed {
        url: String,
        #[source]
        source: reqwest::Error,
    },
}

/// Say, once at startup, who can read `/metrics`.
///
/// The endpoint labels its counters with configured API-key names, each key's
/// request and 429 totals, connected peer names and routing scores. That is a
/// map of who has access to a shared node and of the fleet around it, and none
/// of it is reachable through the authenticated API without credentials. Which
/// way the endpoint is set is worth stating plainly rather than leaving to be
/// discovered with curl.
fn announce_metrics_exposure(
    metrics: &infermesh_core::config::MetricsConfig,
    auth_enabled: bool,
    host: &str,
) {
    if metrics.requires_auth(auth_enabled) {
        eprintln!("/metrics requires an API key, as /v1/* does.");
        return;
    }
    if metrics.is_explicit_opt_out(auth_enabled) {
        eprintln!(
            "WARNING: /metrics is unauthenticated by explicit config while /v1/* requires \
             a key."
        );
        eprintln!(
            "         It discloses API key names, per-key request and 429 counts, peer \
             names and routing scores."
        );
        eprintln!("         Keep it on a trusted network, or remove [metrics] require_auth.");
        return;
    }
    // No auth anywhere: the whole API is open, so /metrics is not the odd one
    // out. Still worth flagging when the listener is not loopback-only, since
    // that is when the disclosure leaves the machine.
    if !host_is_loopback(host) {
        eprintln!(
            "Note: this node binds {host}, and /metrics is unauthenticated (as is the rest \
             of the API)."
        );
        eprintln!("      Configure [auth] to require a key, or firewall the port.");
    }
}

/// Whether a bind host keeps traffic on this machine. A hostname is treated as
/// exposed: guessing that it resolves to loopback would suppress the warning
/// in exactly the case it is for.
/// Let requests in flight finish before the daemon exits.
///
/// By the time this is called the HTTP listener has been told to stop
/// accepting and, for a mesh node, peers have been told to route elsewhere.
/// What remains is work already started: HTTP responses still being written
/// and relay requests being served for peers. Exiting under those used to cut
/// a streaming reply off mid-token with no terminal event, which some clients
/// keep as if it were complete.
///
/// Waits until both are done, or `limit` passes, or a second signal arrives.
/// At the limit, streaming responses are ended with an explicit error event
/// and given a moment to flush; anything else still running is dropped when
/// the process exits, as before.
async fn drain(
    mut serve: tokio::task::JoinHandle<std::io::Result<()>>,
    mesh: Option<&Arc<Mesh>>,
    limit: Duration,
) {
    if limit.is_zero() {
        return;
    }
    eprintln!(
        "Shutting down: waiting up to {}s for requests in flight. Signal again to stop now.",
        limit.as_secs()
    );
    let relays_done = async {
        while mesh.is_some_and(|m| m.relays_in_flight() > 0) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let finished = async {
        let (served, ()) = tokio::join!(&mut serve, relays_done);
        match served {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::error!(error = %e, "server error during shutdown"),
            Err(e) => tracing::error!("Server task panicked during shutdown: {e}"),
        }
    };
    tokio::select! {
        () = finished => {
            tracing::info!("all requests finished; exiting");
        }
        () = tokio::time::sleep(limit) => {
            tracing::warn!(
                drain_secs = limit.as_secs(),
                relays_in_flight = mesh.map(|m| m.relays_in_flight()).unwrap_or(0),
                "shutdown drain deadline reached with requests still in flight; ending them"
            );
            shutdown::end_streams_now();
            // Long enough for the final event to be written out. The
            // responses end right after it, so this usually returns early.
            let _ = tokio::time::timeout(STREAM_FLUSH_GRACE, &mut serve).await;
        }
        () = shutdown_signal() => {
            tracing::warn!("second shutdown signal; exiting without waiting");
            shutdown::end_streams_now();
            let _ = tokio::time::timeout(STREAM_FLUSH_GRACE, &mut serve).await;
        }
    }
}

/// How long streaming responses are given to write their final event once the
/// drain deadline has passed.
const STREAM_FLUSH_GRACE: Duration = Duration::from_millis(500);

/// How long `infermesh health` waits for an answer. Short on purpose: a
/// daemon that takes longer than this to say "ok" is not healthy, and the
/// probe has to finish inside the orchestrator's own check timeout.
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// GET `url` and succeed only on a 200.
///
/// `/health` is outside the auth layer, so this needs no key and works the
/// same on a node with `[auth]` configured. It reports liveness, that the
/// process is serving HTTP, and nothing about the inference backend: a node
/// whose backend is down is still a working mesh router, and restarting it
/// would not bring the backend back.
async fn probe_health(url: &str, timeout: Duration) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .context("failed to build HTTP client")?;
    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("no answer from {url}"))?;
    if response.status() != reqwest::StatusCode::OK {
        bail!("{url} answered HTTP {}", response.status());
    }
    Ok(())
}

/// Environment variable the CLI reads an API key from.
const API_KEY_ENV: &str = "INFERMESH_API_KEY";

/// The key the CLI should present to `target`.
fn cli_api_key(
    flag: Option<String>,
    target: &daemon::Target,
    auth: &infermesh_core::config::AuthConfig,
) -> Option<String> {
    choose_api_key(flag, std::env::var(API_KEY_ENV).ok(), target.origin, auth)
}

/// Pick the API key for a CLI request, in order: the `--api-key` flag, the
/// environment, then this data directory's own config.
///
/// The flag used to be the only way, which put the secret in the process
/// list and the shell history. The environment avoids both.
///
/// The config key is the convenience: someone who can read this directory's
/// infermesh.toml already holds the key, so making them copy it onto a
/// command line added exposure and no protection. It is offered only to the
/// daemon that config belongs to. When the operator named a host or port
/// themselves the target may be any machine at all, and sending it this
/// node's secret would hand the key to whatever answers there.
fn choose_api_key(
    flag: Option<String>,
    env: Option<String>,
    origin: daemon::Origin,
    auth: &infermesh_core::config::AuthConfig,
) -> Option<String> {
    let present = |k: Option<String>| k.filter(|k| !k.is_empty());
    if let Some(key) = present(flag).or_else(|| present(env)) {
        return Some(key);
    }
    if origin == daemon::Origin::Flags {
        return None;
    }
    // The commands that need a key are mostly management ones, so prefer a
    // key that can do them: the single api_key is always admin, then a named
    // admin key, and only then an inference key, which still serves `models`
    // and a reduced `status`.
    present(auth.api_key.clone())
        .or_else(|| {
            auth.keys
                .iter()
                .find(|k| {
                    !k.key.is_empty()
                        && k.resolved_scope() == Ok(infermesh_core::config::KeyScope::Admin)
                })
                .map(|k| k.key.clone())
        })
        .or_else(|| {
            auth.keys
                .iter()
                .find(|k| !k.key.is_empty())
                .map(|k| k.key.clone())
        })
}

/// Say at startup which keys exist and what each may do. Scopes decide who
/// can change the mesh, so an operator should be able to read them off the
/// log rather than infer them from the config. Names only, never a secret.
fn announce_auth(auth: &AuthState) {
    if !auth.is_enabled() {
        return;
    }
    let scopes = auth.key_scopes();
    tracing::info!(keys = scopes.len(), "HTTP API authentication enabled");
    for (name, scope) in scopes {
        tracing::info!(key = %name, scope = scope.as_str(), "API key");
    }
}

fn host_is_loopback(host: &str) -> bool {
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => host.eq_ignore_ascii_case("localhost"),
    }
}

/// Warn when the daemon that answered is not the node the data directory
/// belongs to.
///
/// The record resolves this in the normal case, and an explicit `--host`/
/// `--port` is the operator's own choice. What is left is a directory whose
/// daemon has never run (or was stopped), where the address falls back to
/// `[proxy]` config and some other node on the default port answers happily.
/// That is the original failure: a well-formed answer about the wrong node
/// with nothing to indicate it. Nothing here can pick the right node, but it
/// can refuse to let the wrong one pass unremarked.
fn warn_if_a_different_node_answered(
    data_dir: &Path,
    target: &daemon::Target,
    status: &serde_json::Value,
) {
    if target.origin != daemon::Origin::Config {
        return;
    }
    // Without an identity the directory does not name a node, so there is no
    // claim for the answer to contradict.
    let Ok(identity) = NodeIdentity::load(&data_dir.join("identity.key")) else {
        return;
    };
    let Some(answered) = status.get("node_name").and_then(|v| v.as_str()) else {
        return;
    };
    let ours = resolve_node_name(data_dir, Some(&identity));
    if answered == ours {
        return;
    }
    eprintln!(
        "Warning: this answer is from node \"{answered}\", but {} belongs to node \"{ours}\".",
        data_dir.display()
    );
    eprintln!(
        "         No daemon has recorded itself there, so the address came from \
         [proxy] in infermesh.toml."
    );
    eprintln!("         Start that node, or pass --host/--port for the one you meant.");
}

/// Fetch `/v1/status` from a resolved daemon. The single place that knows how
/// to reach a daemon's status, so `status` and `models` cannot drift apart in
/// how they authenticate or how they report a failure.
/// Nodes one hop past each connected peer, by the peer's fingerprint, as a
/// running daemon reports them. `None` when no daemon answers, or the key in
/// use is not an admin key and so is not shown topology.
async fn running_daemon_neighbors(
    data_dir: &Path,
) -> Option<std::collections::HashMap<String, Vec<serde_json::Value>>> {
    let config = Config::load(data_dir).ok()?;
    let target = daemon::resolve(data_dir, None, None, &config.proxy.host, config.proxy.port);
    let api_key = cli_api_key(None, &target, &config.auth);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(config.timeouts.status_cli_secs))
        .build()
        .ok()?;
    let status = fetch_daemon_status(&client, &target, api_key.as_deref())
        .await
        .ok()?;
    neighbors_by_peer(&status)
}

fn neighbors_by_peer(
    status: &serde_json::Value,
) -> Option<std::collections::HashMap<String, Vec<serde_json::Value>>> {
    let peers = status.get("peers")?.as_array()?;
    Some(
        peers
            .iter()
            .filter_map(|p| {
                let fp = p.get("fingerprint")?.as_str()?.to_string();
                let list = p
                    .get("neighbors")
                    .and_then(|n| n.as_array())
                    .cloned()
                    .unwrap_or_default();
                Some((fp, list))
            })
            .collect(),
    )
}

/// One line per node past a peer. Says who reported it, because the list is
/// that peer's claim and nothing here has checked it.
fn neighbor_lines(neighbors: &[serde_json::Value], via: &str) -> Vec<String> {
    neighbors
        .iter()
        .filter_map(|n| {
            let fp = n.get("fingerprint")?.as_str()?;
            let name = n.get("node_name")?.as_str()?;
            Some(format!("      {fp} -- {name} (reported by {via})"))
        })
        .collect()
}

async fn fetch_daemon_status(
    client: &reqwest::Client,
    target: &daemon::Target,
    api_key: Option<&str>,
) -> std::result::Result<serde_json::Value, DaemonQueryError> {
    let url = format!("{}/v1/status", target.base_url());
    let mut request = client.get(&url);
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let resp = request
        .send()
        .await
        .map_err(DaemonQueryError::Unreachable)?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err(DaemonQueryError::Unauthorized { url });
    }
    if !resp.status().is_success() {
        return Err(DaemonQueryError::Http {
            url,
            status: resp.status(),
        });
    }
    resp.json()
        .await
        .map_err(|source| DaemonQueryError::Malformed { url, source })
}

async fn add_peer_at_runtime(
    invite: &str,
    target: &daemon::Target,
    api_key: Option<&str>,
) -> Result<()> {
    let url = format!("{}/v1/peers", target.base_url());
    let client = reqwest::Client::builder()
        .build()
        .context("failed to build HTTP client")?;
    let mut request = client
        .post(&url)
        .json(&serde_json::json!({ "invite": invite }));
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }

    let resp = request.send().await.with_context(|| {
        format!(
            "cannot reach InferMesh daemon at {url}. {}",
            target.failure_hint()
        )
    })?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let msg = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
            })
            .unwrap_or(body);
        bail!("could not add peer (HTTP {status}): {msg}");
    }

    let body: serde_json::Value = resp.json().await.context("failed to parse response")?;
    let fingerprint = body
        .get("fingerprint")
        .and_then(|f| f.as_str())
        .unwrap_or("?");
    let addr = body.get("addr").and_then(|a| a.as_str()).unwrap_or("?");
    println!("Connected to peer at {addr} (fingerprint {fingerprint}).");
    println!("Use `infermesh peers remove {fingerprint}` to forget it.");
    Ok(())
}

/// Drive a `infermesh models pull` request through the local daemon and print
/// the peer's streamed pull progress. The daemon relays the pull to the peer
/// over the mesh; we just render the NDJSON it streams back.
async fn pull_model_on_peer(
    model: &str,
    peer: Option<&str>,
    anywhere: bool,
    daemon_target: &daemon::Target,
    api_key: Option<&str>,
) -> Result<()> {
    use tokio_stream::StreamExt;

    if peer.is_none() && !anywhere {
        bail!("specify --peer <node> or --anywhere");
    }

    let url = format!("{}/v1/models/pull", daemon_target.base_url());
    let client = reqwest::Client::builder()
        .build()
        .context("failed to build HTTP client")?;
    let mut request = client.post(&url).json(&serde_json::json!({
        "model": model,
        "peer": peer,
        "anywhere": anywhere,
    }));
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }

    let resp = request.send().await.with_context(|| {
        format!(
            "cannot reach InferMesh daemon at {url}. {}",
            daemon_target.failure_hint()
        )
    })?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let msg = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
            })
            .unwrap_or(body);
        bail!("pull failed (HTTP {status}): {msg}");
    }

    let peer_label = peer
        .map(str::to_string)
        .unwrap_or_else(|| "a peer".to_string());
    println!("Pulling '{model}' on {peer_label} ...");

    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let mut in_progress = false;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("error reading pull progress")?;
        buf.extend_from_slice(&chunk);
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line[..line.len() - 1]);
            let line = line.trim();
            if !line.is_empty() {
                print_pull_line(line, &mut in_progress);
            }
        }
    }
    if in_progress {
        println!();
    }
    Ok(())
}

/// Render one NDJSON pull-progress line from Ollama. Download lines
/// (`total`/`completed`) update in place; status-only lines print on their
/// own line.
fn print_pull_line(line: &str, in_progress: &mut bool) {
    use std::io::Write;
    let v: serde_json::Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => {
            println!("{line}");
            return;
        }
    };
    if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
        if *in_progress {
            println!();
            *in_progress = false;
        }
        eprintln!("error: {err}");
        return;
    }
    let status = v.get("status").and_then(|s| s.as_str()).unwrap_or("");
    match (
        v.get("total").and_then(|t| t.as_u64()),
        v.get("completed").and_then(|c| c.as_u64()),
    ) {
        (Some(total), Some(completed)) if total > 0 => {
            let pct = completed as f64 / total as f64 * 100.0;
            print!(
                "\r{status}: {pct:5.1}% ({:.0}/{:.0} MB)   ",
                completed as f64 / 1e6,
                total as f64 / 1e6
            );
            let _ = std::io::stdout().flush();
            *in_progress = true;
        }
        _ => {
            if *in_progress {
                println!();
                *in_progress = false;
            }
            println!("{status}");
        }
    }
}

/// Parse the address an invite advertises, defaulting to the loopback mesh
/// port when none was given.
///
/// Port 0 parses as a socket address and means "any free port" to a listener,
/// but an invite is a dial target: nothing can connect to it. Rejected here so
/// it surfaces as a clear error on the node creating the code, rather than as
/// an unexplained connection failure on whoever redeems it.
/// Address an invite advertises when the operator did not pass `--addr`.
///
/// The port is the one this node's mesh listener uses: the running daemon's,
/// as it recorded it, and otherwise the configured one. It used to be a fixed
/// 9990, so a node on any other mesh port minted invites that pointed at a
/// port nothing was listening on, and the peer redeeming one saw a connect
/// timeout with nothing tying it back to the invite.
///
/// The host stays loopback. The listener binds a wildcard address, which says
/// nothing about which of the machine's addresses a peer can reach, and
/// encoding a guess would produce invites that fail in ways just as hard to
/// trace. `warn_if_local_only` tells the operator instead.
fn default_advertise_addr(running_mesh_port: Option<u16>, configured_mesh_port: u16) -> SocketAddr {
    let port = running_mesh_port.unwrap_or(configured_mesh_port);
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

fn parse_advertise_addr(raw: &str) -> Result<SocketAddr> {
    let parsed: SocketAddr = raw.parse().map_err(|_| {
        anyhow!(
            "invalid address format. Use ip:port for IPv4 \
             (`192.168.1.10:9990`) or [ip]:port for IPv6 \
             (`[2001:db8::1]:9990`)."
        )
    })?;
    if parsed.port() == 0 {
        bail!(
            "port 0 is not a reachable address, so an invite advertising it cannot \
             be redeemed. Pass the port this node's mesh listener is actually bound \
             to (`--mesh-port` on `infermesh start`, or `[mesh] port` in infermesh.toml)."
        );
    }
    Ok(parsed)
}

/// The address this machine would use to reach the rest of the network, if it
/// has one. Used only to make the loopback warning actionable.
///
/// Connecting a UDP socket sends nothing; it asks the kernel which local
/// address it would route from. The destination is from the documentation
/// range (RFC 5737), so even a stack that did emit a packet has nowhere to
/// deliver it.
fn outbound_ip() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// What to tell the operator about an invite that advertises `addr`, or
/// `None` when the address is one another machine could dial.
fn local_only_warning(addr: SocketAddr, suggestion: Option<IpAddr>) -> Option<String> {
    if !addr.ip().is_loopback() {
        return None;
    }
    let mut msg = format!(
        "Warning: this invite advertises {addr}, a loopback address. It only works \
         for a node on this same machine."
    );
    let example = match suggestion {
        Some(ip) => {
            msg.push_str(&format!(
                "\n         This machine's network address appears to be {ip}."
            ));
            SocketAddr::new(ip, addr.port()).to_string()
        }
        None => format!("<this-machine-ip>:{}", addr.port()),
    };
    msg.push_str(&format!(
        "\n         For another machine, create it with: infermesh invite create --addr {example}"
    ));
    Some(msg)
}

/// Tell the operator when the edit they just made becomes real.
///
/// These commands only write the file. A running daemon re-reads it on a short
/// interval, so the change lands within a few seconds rather than instantly,
/// and a node that is not running picks it up at startup. Saying so matters
/// most for `revoke`: an operator cutting off a peer should know whether they
/// are already protected or still counting seconds.
fn print_trust_takes_effect() {
    println!(
        "A running node applies this within {}s; a stopped one picks it up on next start.",
        infermesh_net::mesh::TRUST_POLICY_RELOAD_INTERVAL.as_secs()
    );
}

/// The peers this node has saved, for turning a fingerprint or name into a
/// key. Read synchronously and leniently: an absent or unreadable file means
/// only the full key form can be resolved, which the error then says.
fn saved_peers_for_trust(data_dir: &Path) -> Vec<infermesh_net::peers_file::SavedPeer> {
    std::fs::read_to_string(PeersFile::default_path(data_dir))
        .ok()
        .and_then(|body| serde_json::from_str::<PeersFile>(&body).ok())
        .map(|file| file.peers)
        .unwrap_or_default()
}

fn peer_fingerprint(key: &[u8; 32]) -> String {
    bs58::encode(&key[..8]).into_string()
}

/// Turn what the operator typed into the 64-hex public key `trust.toml`
/// stores.
///
/// Every other command shows and accepts the short fingerprint, and the trust
/// commands alone demanded the full key, which no command printed. Accepted
/// here, in order: the full key; a saved peer's fingerprint; a saved peer's
/// node name, if exactly one has it. Names are not unique, and a grant is an
/// authorization decision, so an ambiguous name is refused, not guessed at.
fn resolve_trust_peer(arg: &str, saved: &[infermesh_net::peers_file::SavedPeer]) -> Result<String> {
    use infermesh_core::trust::{hex_decode_32, hex_encode_32};
    let arg = arg.trim();
    if let Some(key) = hex_decode_32(arg) {
        return Ok(hex_encode_32(&key));
    }
    if let Some(peer) = saved
        .iter()
        .find(|p| peer_fingerprint(&p.public_key) == arg)
    {
        return Ok(hex_encode_32(&peer.public_key));
    }
    let describe = |peers: &[&infermesh_net::peers_file::SavedPeer]| {
        peers
            .iter()
            .map(|p| format!("{} ({})", peer_fingerprint(&p.public_key), p.node_name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let named: Vec<_> = saved.iter().filter(|p| p.node_name == arg).collect();
    match named.as_slice() {
        [one] => Ok(hex_encode_32(&one.public_key)),
        [] => {
            let all: Vec<_> = saved.iter().collect();
            let known = if all.is_empty() {
                "This node has no saved peers.".to_string()
            } else {
                format!("Saved peers: {}", describe(&all))
            };
            bail!(
                "'{arg}' is not a 64-hex public key and matches no saved peer by \
                 fingerprint or node name.\n{known}"
            )
        }
        several => bail!(
            "'{arg}' names {} saved peers; use a fingerprint to say which: {}",
            several.len(),
            describe(several)
        ),
    }
}

/// Warning for `trust show` and `trust list` when the file they read is gone
/// but a daemon has recorded itself in the same data directory.
///
/// A daemon deliberately keeps the policy it last loaded when `trust.toml`
/// vanishes (a missing file is more likely an accident mid-rewrite than an
/// instruction to open the node up), so in that state the file-derived output
/// of these commands is not what the node enforces. Without this note,
/// deleting the file looks like it reset the policy when it did not.
fn missing_trust_file_warning(trust_file_exists: bool, daemon_pid: Option<u32>) -> Option<String> {
    if trust_file_exists {
        return None;
    }
    let pid = daemon_pid?;
    Some(format!(
        "warning: trust.toml does not exist, but a daemon (pid {pid}) is recorded as running \
         from this data directory.\n\
         If it is running, it is still enforcing the policy it last loaded, not the default \
         shown here.\n\
         To replace that policy, write one explicitly (for example `infermesh trust default \
         --allow`), or restart the node."
    ))
}

fn run_trust(data_dir: &Path, action: TrustAction) -> Result<()> {
    use infermesh_core::trust::TrustPolicy;
    let path = TrustPolicy::default_path(data_dir);
    let mut policy = TrustPolicy::load(data_dir).context("failed to load trust.toml")?;
    let saved = saved_peers_for_trust(data_dir);

    if matches!(action, TrustAction::Show | TrustAction::List)
        && let Some(warning) = missing_trust_file_warning(
            path.exists(),
            daemon::DaemonEndpoint::load(data_dir).map(|d| d.pid),
        )
    {
        eprintln!("{warning}");
    }

    match action {
        TrustAction::Show => {
            let s = toml::to_string_pretty(&policy).context("failed to serialize trust policy")?;
            print!("{s}");
        }
        TrustAction::List => {
            println!("default_allow = {}", policy.default_allow);
            if policy.grants.is_empty() {
                println!("(no grants)");
            } else {
                println!("{} grant(s):", policy.grants.len());
                for g in &policy.grants {
                    // Shown the way `peers list` shows a peer, so a grant can
                    // be matched to a row there by eye. A key that is not
                    // valid hex (a hand-edited file) is shown as written.
                    let short = match infermesh_core::trust::hex_decode_32(&g.peer) {
                        Some(key) => {
                            let fp = peer_fingerprint(&key);
                            match saved.iter().find(|p| p.public_key == key) {
                                Some(p) => format!("{fp} ({})", p.node_name),
                                None => fp,
                            }
                        }
                        None => g.peer.clone(),
                    };
                    let rate = g
                        .rate_per_minute
                        .map(|n| format!("{n}/min"))
                        .unwrap_or_else(|| "unlimited".into());
                    let exp = g
                        .expires_at
                        .map(|t| format!("expires {t}"))
                        .unwrap_or_else(|| "no expiry".into());
                    let pull = if g.allow_pull { "pull=yes  " } else { "" };
                    let note = g.note.as_deref().unwrap_or("");
                    println!(
                        "  {short}  models={:?}  rate={rate}  {exp}  {pull}{note}",
                        g.models
                    );
                }
            }
        }
        TrustAction::Add {
            peer,
            models,
            rate,
            expires_hours,
            note,
            allow_pull,
        } => {
            let peer = resolve_trust_peer(&peer, &saved)?;
            let expires_at = match expires_hours {
                None => None,
                Some(h) => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    // Checked: an enormous value wrapped to a time in the
                    // past, writing a grant that had already expired.
                    Some(
                        h.checked_mul(3600)
                            .and_then(|secs| now.checked_add(secs))
                            .context("--expires-hours is too large")?,
                    )
                }
            };
            policy
                .upsert_grant(&peer, models, rate, expires_at, note, allow_pull)
                .map_err(|e| anyhow!(e))?;
            policy.save(&path).context("failed to write trust.toml")?;
            println!(
                "Wrote grant for {} to {}.",
                peer_fingerprint(
                    &infermesh_core::trust::hex_decode_32(&peer).expect("resolved to 64 hex")
                ),
                path.display()
            );
            if allow_pull {
                println!(
                    "This peer may also make this node download the models the grant covers \
                     (`infermesh models pull`)."
                );
            }
            print_trust_takes_effect();
        }
        TrustAction::Revoke { peer } => {
            let peer = resolve_trust_peer(&peer, &saved)?;
            policy.revoke_peer(&peer).map_err(|e| anyhow!(e))?;
            policy.save(&path).context("failed to write trust.toml")?;
            println!("Revoked peer in {}.", path.display());
            println!(
                "The peer is now denied every model, whatever default_allow says. \
                 To drop the entry and return the peer to the default, use `infermesh trust remove`."
            );
            print_trust_takes_effect();
        }
        TrustAction::Remove { peer } => {
            let peer = resolve_trust_peer(&peer, &saved)?;
            if !policy.remove_grant(&peer).map_err(|e| anyhow!(e))? {
                bail!(
                    "no trust entry for that peer in {}; it is already judged by the default \
                     (default_allow = {})",
                    path.display(),
                    policy.default_allow
                );
            }
            policy.save(&path).context("failed to write trust.toml")?;
            println!(
                "Removed the peer's entry from {}. It is now judged by the default \
                 (default_allow = {}).",
                path.display(),
                policy.default_allow
            );
            print_trust_takes_effect();
        }
        TrustAction::Default { allow, deny } => {
            if !allow && !deny {
                bail!("specify --allow or --deny");
            }
            policy.default_allow = allow;
            policy.save(&path).context("failed to write trust.toml")?;
            println!(
                "default_allow set to {} in {}.",
                policy.default_allow,
                path.display()
            );
            print_trust_takes_effect();
        }
    }

    Ok(())
}

#[cfg(test)]
mod cli_parse_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn start_parses_with_no_tofu() {
        let cli = Cli::try_parse_from(["infermesh", "start", "--no-tofu"]).unwrap();
        match cli.command {
            Commands::Start { no_tofu, .. } => assert!(no_tofu),
            _ => panic!("expected Start"),
        }
    }

    #[test]
    fn start_parses_default_no_tofu_off() {
        let cli = Cli::try_parse_from(["infermesh", "start"]).unwrap();
        match cli.command {
            Commands::Start { no_tofu, .. } => assert!(!no_tofu),
            _ => panic!("expected Start"),
        }
    }

    #[test]
    fn init_rotate_requires_yes() {
        // --rotate without --yes should be a clap error (the `requires` rule).
        assert!(Cli::try_parse_from(["infermesh", "init", "--rotate"]).is_err());
    }

    #[test]
    fn init_rotate_with_yes_parses() {
        let cli = Cli::try_parse_from(["infermesh", "init", "--rotate", "--yes"]).unwrap();
        match cli.command {
            Commands::Init { rotate, yes, .. } => {
                assert!(rotate);
                assert!(yes);
            }
            _ => panic!("expected Init"),
        }
    }

    #[test]
    fn invite_create_default_expiry_is_one_hour() {
        let cli = Cli::try_parse_from(["infermesh", "invite", "create"]).unwrap();
        match cli.command {
            Commands::Invite {
                action: InviteAction::Create { expires_hours, .. },
            } => assert_eq!(expires_hours, 1),
            _ => panic!("expected Invite::Create"),
        }
    }

    #[test]
    fn models_json_flag_parses() {
        let cli = Cli::try_parse_from(["infermesh", "models", "--json"]).unwrap();
        match cli.command {
            Commands::Models { json, .. } => assert!(json),
            _ => panic!("expected Models"),
        }
    }

    #[test]
    fn models_takes_a_daemon_address_like_status_does() {
        let cli = Cli::try_parse_from([
            "infermesh",
            "models",
            "--host",
            "10.0.0.5",
            "--port",
            "8081",
        ])
        .unwrap();
        match cli.command {
            Commands::Models { host, port, .. } => {
                assert_eq!(host.as_deref(), Some("10.0.0.5"));
                assert_eq!(port, Some(8081));
            }
            _ => panic!("expected Models"),
        }
    }

    #[test]
    fn an_unspecified_daemon_address_is_left_for_the_resolver() {
        // None, not a baked-in 127.0.0.1:8080: the resolver has to be able to
        // tell "the operator did not say" from "the operator said the default".
        let cli = Cli::try_parse_from(["infermesh", "status"]).unwrap();
        match cli.command {
            Commands::Status { host, port, .. } => {
                assert_eq!(host, None);
                assert_eq!(port, None);
            }
            _ => panic!("expected Status"),
        }
    }

    #[test]
    fn an_invite_cannot_advertise_port_zero() {
        let err = parse_advertise_addr("127.0.0.1:0")
            .expect_err("port 0 cannot be dialed, so it must not be advertised");
        let msg = err.to_string();
        assert!(
            msg.contains("port 0"),
            "the error should name the problem: {msg}"
        );
        assert!(
            msg.contains("--mesh-port"),
            "the error should say where the right port comes from: {msg}"
        );
    }

    #[test]
    fn an_invite_accepts_the_addresses_it_always_did() {
        assert_eq!(
            default_advertise_addr(None, 9990).to_string(),
            "127.0.0.1:9990"
        );
        assert_eq!(
            parse_advertise_addr("192.168.1.10:9990")
                .unwrap()
                .to_string(),
            "192.168.1.10:9990"
        );
        assert_eq!(
            parse_advertise_addr("[2001:db8::1]:9990")
                .unwrap()
                .to_string(),
            "[2001:db8::1]:9990"
        );
        assert!(parse_advertise_addr("not-an-address").is_err());
    }

    /// The default used to be a fixed 127.0.0.1:9990, so a node on any other
    /// mesh port minted invites nobody could redeem (#143).
    #[test]
    fn default_invite_address_uses_this_nodes_mesh_port() {
        // The configured port, when no daemon is running.
        assert_eq!(
            default_advertise_addr(None, 9914).to_string(),
            "127.0.0.1:9914"
        );
        // A running daemon's actual port wins: it may have been started with
        // --mesh-port, which the config file knows nothing about.
        assert_eq!(
            default_advertise_addr(Some(9911), 9914).to_string(),
            "127.0.0.1:9911"
        );
    }

    #[test]
    fn loopback_invite_is_flagged_and_says_what_to_run() {
        let addr: SocketAddr = "127.0.0.1:9914".parse().unwrap();

        let with_ip = local_only_warning(addr, Some("192.168.1.5".parse().unwrap())).unwrap();
        assert!(with_ip.contains("127.0.0.1:9914"), "{with_ip}");
        assert!(
            with_ip.contains("--addr 192.168.1.5:9914"),
            "the suggestion must keep this node's port: {with_ip}"
        );

        let without = local_only_warning(addr, None).unwrap();
        assert!(
            without.contains("--addr <this-machine-ip>:9914"),
            "{without}"
        );

        let v6: SocketAddr = "[::1]:9914".parse().unwrap();
        assert!(
            local_only_warning(v6, None).is_some(),
            "::1 is loopback too"
        );
    }

    #[test]
    fn routable_invite_is_not_flagged() {
        for addr in ["192.168.1.5:9914", "10.0.0.2:9990", "[2001:db8::1]:9990"] {
            assert!(
                local_only_warning(addr.parse().unwrap(), None).is_none(),
                "{addr}"
            );
        }
    }

    #[test]
    fn neighbors_are_read_per_peer_from_an_admin_status_only() {
        let admin = serde_json::json!({
            "peers": [
                { "fingerprint": "hubfp", "neighbors": [
                    { "node_name": "spoke-c", "fingerprint": "cfp", "public_key": "ab" }
                ]},
                // A daemon from before the field existed.
                { "fingerprint": "oldfp" }
            ]
        });
        let map = neighbors_by_peer(&admin).expect("admin view has peers");
        assert_eq!(
            neighbor_lines(&map["hubfp"], "hub"),
            ["      cfp -- spoke-c (reported by hub)"]
        );
        assert!(map["oldfp"].is_empty());

        // The inference view has no peers, so nothing is claimed about them.
        let inference = serde_json::json!({ "scope": "inference", "mesh_models": [] });
        assert!(neighbors_by_peer(&inference).is_none());
    }

    #[test]
    fn peers_list_json_flag_parses() {
        let cli = Cli::try_parse_from(["infermesh", "peers", "list", "--json"]).unwrap();
        match cli.command {
            Commands::Peers {
                action: PeersAction::List { json },
            } => assert!(json),
            _ => panic!("expected Peers::List"),
        }
    }

    fn saved(name: &str, first_byte: u8) -> infermesh_net::peers_file::SavedPeer {
        let mut public_key = [7u8; 32];
        public_key[0] = first_byte;
        infermesh_net::peers_file::SavedPeer {
            addr: "127.0.0.1:9990".parse().unwrap(),
            public_key,
            node_name: name.to_string(),
        }
    }

    /// The trust commands took only a 64-hex key that no command printed
    /// (#152). They take what `peers list` shows.
    #[test]
    fn trust_peer_resolves_from_key_fingerprint_or_name() {
        let peers = [saved("node-b", 1), saved("node-c", 2)];
        let key_b = infermesh_core::trust::hex_encode_32(&peers[0].public_key);

        assert_eq!(resolve_trust_peer(&key_b, &peers).unwrap(), key_b);
        // Either case, and stray whitespace from a paste, are the same key.
        assert_eq!(
            resolve_trust_peer(&format!(" {} ", key_b.to_uppercase()), &peers).unwrap(),
            key_b
        );
        assert_eq!(
            resolve_trust_peer(&peer_fingerprint(&peers[0].public_key), &peers).unwrap(),
            key_b
        );
        assert_eq!(resolve_trust_peer("node-b", &peers).unwrap(), key_b);
        // A full key needs no saved peer: granting ahead of a connection.
        assert_eq!(resolve_trust_peer(&key_b, &[]).unwrap(), key_b);
    }

    #[test]
    fn missing_trust_file_is_flagged_only_when_a_daemon_is_recorded() {
        let warning = missing_trust_file_warning(false, Some(4242)).expect("should warn");
        assert!(warning.contains("4242"), "{warning}");
        assert!(warning.contains("still enforcing"), "{warning}");
        // The file is there: what the command prints is what gets loaded.
        assert!(missing_trust_file_warning(true, Some(4242)).is_none());
        // No daemon recorded: the default shown is what a start would use.
        assert!(missing_trust_file_warning(false, None).is_none());
    }

    #[test]
    fn trust_peer_refuses_an_ambiguous_name() {
        // Node names are not unique. A grant is an authorization decision,
        // so two peers sharing a name must not resolve to whichever is first.
        let peers = [saved("laptop", 1), saved("laptop", 2)];
        let err = resolve_trust_peer("laptop", &peers)
            .unwrap_err()
            .to_string();
        assert!(err.contains("2 saved peers"), "{err}");
        for p in &peers {
            assert!(err.contains(&peer_fingerprint(&p.public_key)), "{err}");
        }
    }

    #[test]
    fn trust_peer_unknown_says_what_is_known() {
        let peers = [saved("node-b", 1)];
        let err = resolve_trust_peer("nope", &peers).unwrap_err().to_string();
        assert!(err.contains("'nope'"), "{err}");
        assert!(err.contains("node-b"), "{err}");
        assert!(
            err.contains(&peer_fingerprint(&peers[0].public_key)),
            "{err}"
        );

        let none = resolve_trust_peer("nope", &[]).unwrap_err().to_string();
        assert!(none.contains("no saved peers"), "{none}");
        // A near miss on a fingerprint is not a match.
        let mut fp = peer_fingerprint(&peers[0].public_key);
        fp.pop();
        assert!(resolve_trust_peer(&fp, &peers).is_err());
    }

    fn auth_with(
        api_key: Option<&str>,
        keys: &[(&str, &str, Option<&str>)],
    ) -> infermesh_core::config::AuthConfig {
        infermesh_core::config::AuthConfig {
            api_key: api_key.map(str::to_string),
            keys: keys
                .iter()
                .map(|(name, key, scope)| infermesh_core::config::ApiKeyConfig {
                    name: name.to_string(),
                    key: key.to_string(),
                    rate_per_minute: None,
                    scope: scope.map(str::to_string),
                })
                .collect(),
        }
    }

    #[test]
    fn cli_key_prefers_flag_then_environment_then_config() {
        use daemon::Origin;
        let auth = auth_with(Some("from-config"), &[]);
        let pick = |flag: Option<&str>, env: Option<&str>| {
            choose_api_key(
                flag.map(str::to_string),
                env.map(str::to_string),
                Origin::Record,
                &auth,
            )
        };
        assert_eq!(pick(Some("flag"), Some("env")).as_deref(), Some("flag"));
        assert_eq!(pick(None, Some("env")).as_deref(), Some("env"));
        assert_eq!(pick(None, None).as_deref(), Some("from-config"));
        // An empty value is absent, not a key: an unset-but-exported variable
        // must not shadow the config.
        assert_eq!(pick(Some(""), Some("")).as_deref(), Some("from-config"));
    }

    /// This node's key must never be offered to an address the operator typed
    /// in, which may be any machine at all.
    #[test]
    fn cli_never_sends_the_config_key_to_an_explicit_host() {
        use daemon::Origin;
        let auth = auth_with(Some("from-config"), &[("ops", "sk-ops", Some("admin"))]);
        assert_eq!(choose_api_key(None, None, Origin::Flags, &auth), None);
        // A key the operator supplied themselves is theirs to send anywhere.
        assert_eq!(
            choose_api_key(None, Some("env".into()), Origin::Flags, &auth).as_deref(),
            Some("env")
        );
        // The daemon recorded in this directory, or the address this
        // directory's own config names, is the node the key belongs to.
        for origin in [Origin::Record, Origin::Config] {
            assert_eq!(
                choose_api_key(None, None, origin, &auth).as_deref(),
                Some("from-config")
            );
        }
    }

    #[test]
    fn cli_picks_an_admin_key_from_config_when_there_is_one() {
        use daemon::Origin;
        let named = auth_with(
            None,
            &[
                ("alice", "sk-alice", None),
                ("ops", "sk-ops", Some("admin")),
            ],
        );
        assert_eq!(
            choose_api_key(None, None, Origin::Record, &named).as_deref(),
            Some("sk-ops"),
            "an admin key is preferred over an earlier inference key"
        );
        let inference_only = auth_with(None, &[("", "", None), ("alice", "sk-alice", None)]);
        assert_eq!(
            choose_api_key(None, None, Origin::Record, &inference_only).as_deref(),
            Some("sk-alice"),
            "an inference key still serves models and a reduced status"
        );
        assert_eq!(
            choose_api_key(None, None, Origin::Record, &auth_with(None, &[])),
            None
        );
    }

    #[test]
    fn unknown_subcommand_is_rejected() {
        assert!(Cli::try_parse_from(["infermesh", "blah"]).is_err());
    }

    #[test]
    fn start_parses_rendezvous_invite() {
        let cli = Cli::try_parse_from(["infermesh", "start", "--rendezvous", "mesh3-abc"]).unwrap();
        match cli.command {
            Commands::Start { rendezvous, .. } => {
                assert_eq!(rendezvous.as_deref(), Some("mesh3-abc"));
            }
            _ => panic!("expected Start"),
        }
    }

    #[test]
    fn start_rendezvous_defaults_to_none() {
        let cli = Cli::try_parse_from(["infermesh", "start"]).unwrap();
        match cli.command {
            Commands::Start { rendezvous, .. } => assert!(rendezvous.is_none()),
            _ => panic!("expected Start"),
        }
    }

    /// A damaged key and a missing key need different answers. Reporting a
    /// damaged key as missing points the operator at `init`, and from there at
    /// `--rotate`, which would end every peer relationship this node has.
    #[test]
    fn a_damaged_identity_is_not_reported_as_a_missing_one() {
        let dir = tempfile::TempDir::new().unwrap();

        let missing = dir.path().join("absent.key");
        let err = match load_identity(&missing) {
            Ok(_) => panic!("an absent key must not load"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("no identity found") && err.contains("infermesh init"),
            "a genuinely absent key should still point at init: {err}"
        );

        let damaged = dir.path().join("damaged.key");
        std::fs::write(&damaged, b"not a 32 byte ed25519 key").unwrap();
        let err = match load_identity(&damaged) {
            Ok(_) => panic!("a damaged key must not load"),
            Err(e) => e.to_string(),
        };
        assert!(
            !err.contains("no identity found"),
            "a key that is present must not be reported as missing: {err}"
        );
        assert!(
            err.contains("not a valid key"),
            "the damaged case should say what is actually wrong: {err}"
        );
        assert!(
            err.contains("rotate"),
            "the damaged case must warn against rotating: {err}"
        );
    }

    #[test]
    fn rendezvous_refresh_interval_is_two_thirds_of_lease_with_a_floor() {
        // Refresh well before a long lease expires.
        assert_eq!(rendezvous_refresh_secs(3600), 2400);
        assert_eq!(rendezvous_refresh_secs(300), 200);
        // Small or zero leases (e.g. seeded after an initial failure) clamp
        // to the floor so the loop never busy-spins.
        assert_eq!(rendezvous_refresh_secs(0), 30);
        assert_eq!(rendezvous_refresh_secs(30), 30);
        assert_eq!(rendezvous_refresh_secs(60), 40);
    }
}
