mod handlers;
mod prom_metrics;
mod proxy;

use clap::Parser;
use meshgpu_core::capability::ModelCapability;
use meshgpu_core::config::Config;
use meshgpu_core::ollama_client::OllamaClient;
use meshgpu_crypto::identity::NodeIdentity;
use meshgpu_crypto::invite::InviteData;
use meshgpu_net::mesh::Mesh;
use meshgpu_net::peers_file::PeersFile;
use proxy::{AppState, RouterConfig};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn default_data_dir() -> PathBuf {
    if let Some(home) = home::home_dir() {
        home.join(".meshgpu")
    } else {
        PathBuf::from(".meshgpu")
    }
}

#[derive(Parser)]
#[command(
    name = "meshgpu",
    about = "MeshGPU - Peer-to-peer inference sharing for local AI",
    version
)]
struct Cli {
    /// Data directory (default: ~/.meshgpu)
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
    /// Initialize a new MeshGPU node (generate identity)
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
    /// Start the MeshGPU daemon (proxy + mesh listener)
    Start {
        /// HTTP proxy port (overrides meshgpu.toml)
        #[arg(short, long)]
        port: Option<u16>,
        /// HTTP proxy host (overrides meshgpu.toml)
        #[arg(long)]
        host: Option<String>,
        /// QUIC mesh port (overrides meshgpu.toml [mesh] port)
        #[arg(long)]
        mesh_port: Option<u16>,
        /// Ollama server URL (overrides meshgpu.toml)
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
    },
    /// Manage invite codes
    Invite {
        #[command(subcommand)]
        action: InviteAction,
    },
    /// Start only the OpenAI-compatible proxy (no mesh)
    Proxy {
        /// HTTP proxy port (overrides meshgpu.toml)
        #[arg(short, long)]
        port: Option<u16>,
        /// HTTP proxy host (overrides meshgpu.toml)
        #[arg(long)]
        host: Option<String>,
        /// Ollama server URL (overrides meshgpu.toml)
        #[arg(long)]
        ollama_url: Option<String>,
    },
    /// Check available models (local + mesh)
    Models {
        #[arg(long, default_value = "http://localhost:11434")]
        ollama_url: String,
        /// Emit machine-readable JSON instead of a human-formatted listing.
        #[arg(long)]
        json: bool,
    },
    /// Show mesh status (requires running daemon)
    Status {
        /// Proxy host to query
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Proxy port to query
        #[arg(short, long, default_value = "8080")]
        port: u16,
    },
    /// Manage saved peers
    Peers {
        #[command(subcommand)]
        action: PeersAction,
    },
    /// Generate shell completions
    Completions {
        /// Shell to generate completions for
        shell: clap_complete::Shell,
    },
}

#[derive(clap::Subcommand)]
enum InviteAction {
    /// Create an invite code for a peer
    Create {
        /// Override the advertised address (default: 127.0.0.1:9990)
        #[arg(long)]
        addr: Option<String>,
        /// Hours until the invite expires (default: 1). Anyone who captures the
        /// invite before it expires can join the mesh once, so a tight expiry
        /// is the cheapest defense.
        #[arg(long, default_value = "1")]
        expires_hours: u64,
    },
    /// Accept a peer's invite code
    Accept {
        /// The invite code
        code: String,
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
    /// Remove a saved peer by fingerprint (first 8 bytes of public key, base58)
    Remove {
        /// Peer fingerprint to remove
        fingerprint: String,
    },
}

fn data_dir_of(cli: &Cli) -> PathBuf {
    cli.data_dir.clone().unwrap_or_else(default_data_dir)
}

fn load_identity(identity_path: &Path) -> NodeIdentity {
    match NodeIdentity::load(identity_path) {
        Ok(id) => id,
        Err(_) => {
            eprintln!("Error: No identity found. Run `meshgpu init` first.");
            std::process::exit(1);
        }
    }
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
    // Install rustls crypto provider (ring) explicitly since both ring
    // and aws-lc-rs may be pulled in transitively.
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider");

    let cli = Cli::parse();

    let filter = if cli.debug {
        tracing_subscriber::EnvFilter::new("debug")
    } else {
        // Show INFO logs from every crate in the workspace by default.
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            tracing_subscriber::EnvFilter::new(
                "meshgpu=info,meshgpu_net=info,meshgpu_core=info,meshgpu_crypto=info",
            )
        })
    };
    tracing_subscriber::fmt().with_env_filter(filter).init();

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

        Commands::Init { name, rotate, yes } => {
            if identity_path.exists() {
                if !rotate {
                    let identity = match NodeIdentity::load(&identity_path) {
                        Ok(id) => id,
                        Err(e) => {
                            eprintln!("Failed to read existing identity: {e}");
                            std::process::exit(1);
                        }
                    };
                    eprintln!("Identity already exists at {}", identity_path.display());
                    eprintln!("  Fingerprint: {}", identity.fingerprint());
                    eprintln!();
                    eprintln!(
                        "Pass --rotate --yes to replace it. Every peer that already trusts this"
                    );
                    eprintln!("node will need to re-add the new key.");
                    return;
                }

                // --rotate requires --yes (enforced by clap requires).
                if !yes {
                    eprintln!("--rotate also requires --yes to confirm.");
                    std::process::exit(1);
                }

                let backup_path = identity_path.with_extension("key.bak");
                if let Err(e) = std::fs::rename(&identity_path, &backup_path) {
                    eprintln!(
                        "Failed to back up existing identity to {}: {e}",
                        backup_path.display()
                    );
                    std::process::exit(1);
                }
                eprintln!("Previous identity moved to {}", backup_path.display());
            }

            let identity = NodeIdentity::generate();
            if let Err(e) = std::fs::create_dir_all(&data_dir) {
                eprintln!(
                    "Failed to create data directory {}: {e}",
                    data_dir.display()
                );
                std::process::exit(1);
            }
            if let Err(e) = identity.save(&identity_path).await {
                eprintln!("Failed to save identity: {e}");
                std::process::exit(1);
            }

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
                eprintln!("MeshGPU node initialized!");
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
                eprintln!("Next: `meshgpu start` to begin serving.");
            }
        }

        Commands::Start {
            port,
            host,
            mesh_port,
            ollama_url,
            connect,
            no_tofu,
        } => {
            let config = Config::load_or_default(&data_dir);

            let port = port.unwrap_or(config.proxy.port);
            let host = host.unwrap_or(config.proxy.host);
            let ollama_url = ollama_url.unwrap_or(config.ollama.url);
            let mesh_port = mesh_port.unwrap_or(config.mesh.port);
            let peer_timeout = Duration::from_secs(config.timeouts.peer_connect_secs);

            let identity = load_identity(&identity_path);
            eprintln!("Node fingerprint: {}", identity.fingerprint());

            let ollama_client =
                OllamaClient::with_timeout(&ollama_url, config.timeouts.ollama_request_secs);

            // Query Ollama for local models
            let local_models = match ollama_client.list_models().await {
                Ok(tags) => {
                    let count = tags.models.len();
                    tracing::info!(count, url = %ollama_url, "connected to Ollama");
                    tags.models
                        .iter()
                        .map(|m| {
                            tracing::debug!(model = %m.name, "local model available");
                            ModelCapability {
                                name: m.name.clone(),
                                parameter_size: m
                                    .details
                                    .as_ref()
                                    .and_then(|d| d.parameter_size.clone()),
                                quantization: m
                                    .details
                                    .as_ref()
                                    .and_then(|d| d.quantization_level.clone()),
                            }
                        })
                        .collect::<Vec<_>>()
                }
                Err(e) => {
                    tracing::warn!(url = %ollama_url, error = %e, "cannot reach Ollama");
                    Vec::new()
                }
            };

            // Resolve node name: saved name file > friendly fallback derived
            // from the public key. The friendly fallback avoids leaking the
            // operator's hostname to peers.
            let node_name = resolve_node_name(&data_dir, Some(&identity));

            // Start mesh
            let mesh_bind: SocketAddr = format!("0.0.0.0:{mesh_port}")
                .parse()
                .expect("mesh bind address is valid");
            let accept_any = !no_tofu;
            let score_weights = meshgpu_net::metrics::ScoreWeights {
                active_request_penalty_ms: config.mesh.routing.active_request_penalty_ms,
                lifetime_failure_weight: config.mesh.routing.lifetime_failure_weight,
                recent_failure_penalty_ms: config.mesh.routing.recent_failure_penalty_ms,
            };
            let mesh = match Mesh::new(
                identity,
                mesh_bind,
                node_name.clone(),
                ollama_url.clone(),
                Some(data_dir.clone()),
                accept_any,
                score_weights,
            )
            .await
            {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("Failed to start mesh: {e}");
                    std::process::exit(1);
                }
            };
            if no_tofu {
                eprintln!("Trust-on-first-use is DISABLED. Inbound peers must already be trusted.");
            }
            mesh.update_capabilities(local_models).await;

            let mesh = Arc::new(mesh);

            // Reconnect to saved peers (parallel, with per-peer timeout)
            Arc::clone(&mesh).reconnect_saved_peers(peer_timeout).await;

            // Connect to specified peer if --connect provided
            if let Some(invite_code) = connect {
                let invite = InviteData::decode(&invite_code).unwrap_or_else(|e| {
                    eprintln!("Invalid invite code: {e}");
                    std::process::exit(1);
                });
                let fingerprint = bs58::encode(&invite.public_key[..8]).into_string();
                match mesh.connect_to_peer(&invite).await {
                    Ok(()) => {
                        tracing::info!(addr = %invite.addr, fingerprint = %fingerprint, "connected to peer");
                        eprintln!(
                            "Connected to peer at {} (fingerprint {})",
                            invite.addr, fingerprint,
                        );
                        eprintln!("Use `meshgpu peers remove {fingerprint}` to forget it.");
                    }
                    Err(e) => tracing::warn!(error = %e, "failed to connect to peer"),
                }
            }

            // Spawn background tasks and keep their JoinHandles for supervision.
            let mesh_listener = Arc::clone(&mesh);
            let listener_handle = tokio::spawn(async move {
                mesh_listener.accept_connections().await;
            });

            let mesh_health = Arc::clone(&mesh);
            let health_handle = tokio::spawn(async move {
                meshgpu_net::health::run_health_monitor(mesh_health, Duration::from_secs(30)).await;
            });

            tracing::info!(port = mesh_port, "mesh listening on 0.0.0.0");

            // Start HTTP proxy with mesh-aware state
            let state = AppState {
                ollama: ollama_client,
                mesh: Some(Arc::clone(&mesh)),
                api_key: config.auth.api_key.clone(),
                node_name,
            };
            let router_config = RouterConfig {
                allowed_origins: config.cors.allowed_origins.clone(),
            };
            let app = proxy::create_router_with_config(state, router_config);
            let addr = format!("{host}:{port}");

            tracing::info!(url = %format!("http://{addr}/v1"), "proxy listening");
            eprintln!("Generate an invite: meshgpu invite create");

            let listener = match tokio::net::TcpListener::bind(&addr).await {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("Failed to bind {addr}: {e}");
                    std::process::exit(1);
                }
            };

            let serve_handle = tokio::spawn(async move { axum::serve(listener, app).await });

            // Wait for shutdown signal or for any task to exit unexpectedly.
            tokio::select! {
                result = serve_handle => {
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => tracing::error!(error = %e, "server error"),
                        Err(e) => tracing::error!("Server task panicked: {e}"),
                    }
                }
                _ = shutdown_signal() => {
                    tracing::info!("received shutdown signal");
                }
                result = listener_handle => {
                    match result {
                        Ok(()) => tracing::info!("Mesh listener exited"),
                        Err(e) => tracing::error!("Mesh listener panicked: {e}"),
                    }
                }
                result = health_handle => {
                    match result {
                        Ok(()) => tracing::info!("Health monitor exited"),
                        Err(e) => tracing::error!("Health monitor panicked: {e}"),
                    }
                }
            };

            // Persist peers before exit so they are available on next start.
            mesh.save_peers().await;
        }

        Commands::Invite { action } => match action {
            InviteAction::Create {
                addr,
                expires_hours,
            } => {
                let identity = load_identity(&identity_path);

                let advertise_addr: SocketAddr = addr
                    .unwrap_or_else(|| "127.0.0.1:9990".to_string())
                    .parse()
                    .unwrap_or_else(|_| {
                        eprintln!("Invalid address format. Use ip:port");
                        std::process::exit(1);
                    });

                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let invite = InviteData {
                    addr: advertise_addr,
                    public_key: identity.public_key_bytes(),
                    expires_at: Some(now + expires_hours * 3600),
                };

                match invite.encode() {
                    Ok(code) => println!("{code}"),
                    Err(e) => {
                        eprintln!("Failed to encode invite: {e}");
                        std::process::exit(1);
                    }
                }
            }
            InviteAction::Accept { code } => {
                let identity = load_identity(&identity_path);

                let invite = InviteData::decode(&code).unwrap_or_else(|e| {
                    eprintln!("Invalid invite code: {e}");
                    std::process::exit(1);
                });

                eprintln!("Connecting to peer at {}...", invite.addr);

                // Temporary mesh to do the connection test
                let mesh_bind: SocketAddr =
                    "0.0.0.0:0".parse().expect("0.0.0.0:0 is a valid address");
                let node_name = resolve_node_name(&data_dir, Some(&identity));

                let mesh = match Mesh::new(
                    identity,
                    mesh_bind,
                    node_name,
                    "http://localhost:11434".to_string(),
                    None,
                    // accept-only-self test client; no inbound peers expected.
                    false,
                    meshgpu_net::metrics::ScoreWeights::default(),
                )
                .await
                {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("Failed to create mesh endpoint: {e}");
                        std::process::exit(1);
                    }
                };

                let fingerprint = bs58::encode(&invite.public_key[..8]).into_string();
                match mesh.connect_to_peer(&invite).await {
                    Ok(()) => {
                        eprintln!("Connected to peer (fingerprint {fingerprint}).");
                        eprintln!("Peer capabilities:");
                        for (name, peer_name) in mesh.all_mesh_models().await {
                            eprintln!("  {} (from {})", name, peer_name);
                        }
                        eprintln!();
                        eprintln!("Note: This was a one-shot connection test.");
                        eprintln!(
                            "To stay connected, use `meshgpu start` and connect will persist."
                        );
                    }
                    Err(e) => {
                        eprintln!("Failed to connect: {e}");
                        std::process::exit(1);
                    }
                }
            }
        },

        Commands::Proxy {
            port,
            host,
            ollama_url,
        } => {
            let config = Config::load_or_default(&data_dir);

            let port = port.unwrap_or(config.proxy.port);
            let host = host.unwrap_or(config.proxy.host);
            let ollama_url = ollama_url.unwrap_or(config.ollama.url);
            // Proxy mode has no mesh, but the identity is still consulted for
            // the friendly fallback name if node_name.txt is absent.
            let identity_for_name = NodeIdentity::load(&identity_path).ok();
            let node_name = resolve_node_name(&data_dir, identity_for_name.as_ref());

            let client =
                OllamaClient::with_timeout(&ollama_url, config.timeouts.ollama_request_secs);
            match client.list_models().await {
                Ok(tags) => {
                    let count = tags.models.len();
                    eprintln!("Connected to Ollama ({count} models)");
                }
                Err(e) => {
                    tracing::warn!(url = %ollama_url, error = %e, "cannot reach Ollama");
                }
            }

            let state = AppState {
                ollama: client,
                mesh: None,
                api_key: config.auth.api_key.clone(),
                node_name,
            };
            let router_config = RouterConfig {
                allowed_origins: config.cors.allowed_origins.clone(),
            };
            let app = proxy::create_router_with_config(state, router_config);
            let addr = format!("{host}:{port}");
            tracing::info!(url = %format!("http://{addr}/v1"), "proxy listening");

            let listener = match tokio::net::TcpListener::bind(&addr).await {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("Failed to bind {addr}: {e}");
                    std::process::exit(1);
                }
            };

            let serve_handle = tokio::spawn(async move { axum::serve(listener, app).await });

            tokio::select! {
                result = serve_handle => {
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => tracing::error!(error = %e, "server error"),
                        Err(e) => tracing::error!("Server task panicked: {e}"),
                    }
                }
                _ = shutdown_signal() => {
                    tracing::info!("received shutdown signal");
                }
            };
        }

        Commands::Models { ollama_url, json } => {
            let client = OllamaClient::new(&ollama_url);
            match client.list_models().await {
                Ok(tags) => {
                    if json {
                        match serde_json::to_string_pretty(&serde_json::json!({
                            "models": tags.models.iter().map(|m| serde_json::json!({
                                "name": m.name,
                                "parameter_size": m.details.as_ref().and_then(|d| d.parameter_size.clone()),
                                "quantization": m.details.as_ref().and_then(|d| d.quantization_level.clone()),
                                "size": m.size,
                                "modified_at": m.modified_at,
                            })).collect::<Vec<_>>(),
                        })) {
                            Ok(s) => println!("{s}"),
                            Err(e) => {
                                eprintln!("Failed to serialize: {e}");
                                std::process::exit(1);
                            }
                        }
                    } else if tags.models.is_empty() {
                        println!("No local models. Pull one with: ollama pull <model>");
                    } else {
                        println!("Local models:");
                        for m in &tags.models {
                            let details = m
                                .details
                                .as_ref()
                                .map(|d| {
                                    format!(
                                        " ({}, {})",
                                        d.parameter_size.as_deref().unwrap_or("?"),
                                        d.quantization_level.as_deref().unwrap_or("?")
                                    )
                                })
                                .unwrap_or_default();
                            println!("  {}{details}", m.name);
                        }
                    }
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                }
            }
        }

        Commands::Status { host, port } => {
            let config = Config::load_or_default(&data_dir);
            let url = format!("http://{host}:{port}/v1/status");
            let client = match reqwest::Client::builder()
                .timeout(Duration::from_secs(config.timeouts.status_cli_secs))
                .build()
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("Failed to build HTTP client: {e}");
                    std::process::exit(1);
                }
            };
            match client.get(&url).send().await {
                Ok(resp) => {
                    if resp.status().is_success() {
                        match resp.json::<serde_json::Value>().await {
                            Ok(status) => match serde_json::to_string_pretty(&status) {
                                Ok(s) => println!("{s}"),
                                Err(e) => {
                                    eprintln!("Failed to format response: {e}");
                                    std::process::exit(1);
                                }
                            },
                            Err(e) => {
                                eprintln!("Failed to parse response: {e}");
                                std::process::exit(1);
                            }
                        }
                    } else {
                        eprintln!("Error: HTTP {}", resp.status());
                        std::process::exit(1);
                    }
                }
                Err(e) => {
                    eprintln!("Cannot reach MeshGPU daemon: {e}");
                    eprintln!("Is `meshgpu start` running?");
                    std::process::exit(1);
                }
            }
        }

        Commands::Peers { action } => {
            let peers_path = PeersFile::default_path(&data_dir);
            match action {
                PeersAction::List { json } => {
                    let file = PeersFile::load(&peers_path).await.unwrap_or_default();
                    if json {
                        let entries: Vec<_> = file
                            .peers
                            .iter()
                            .map(|peer| {
                                serde_json::json!({
                                    "fingerprint": bs58::encode(&peer.public_key[..8]).into_string(),
                                    "node_name": peer.node_name,
                                    "addr": peer.addr.to_string(),
                                })
                            })
                            .collect();
                        match serde_json::to_string_pretty(&serde_json::json!({
                            "peers": entries,
                        })) {
                            Ok(s) => println!("{s}"),
                            Err(e) => {
                                eprintln!("Failed to serialize: {e}");
                                std::process::exit(1);
                            }
                        }
                    } else if file.peers.is_empty() {
                        println!("No saved peers.");
                    } else {
                        println!("Saved peers ({}):", file.peers.len());
                        for peer in &file.peers {
                            let fp = bs58::encode(&peer.public_key[..8]).into_string();
                            println!("  {} -- {} ({})", fp, peer.node_name, peer.addr);
                        }
                    }
                }
                PeersAction::Remove { fingerprint } => {
                    let mut file = PeersFile::load(&peers_path).await.unwrap_or_default();
                    let before = file.peers.len();
                    file.peers
                        .retain(|p| bs58::encode(&p.public_key[..8]).into_string() != fingerprint);
                    if file.peers.len() == before {
                        eprintln!("No peer found with fingerprint '{fingerprint}'");
                        std::process::exit(1);
                    }
                    if let Err(e) = file.save(&peers_path).await {
                        eprintln!("Failed to save peers file: {e}");
                        std::process::exit(1);
                    }
                    println!("Removed peer with fingerprint '{fingerprint}'.");
                }
            }
        }
    }
}

#[cfg(test)]
mod cli_parse_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn start_parses_with_no_tofu() {
        let cli = Cli::try_parse_from(["meshgpu", "start", "--no-tofu"]).unwrap();
        match cli.command {
            Commands::Start { no_tofu, .. } => assert!(no_tofu),
            _ => panic!("expected Start"),
        }
    }

    #[test]
    fn start_parses_default_no_tofu_off() {
        let cli = Cli::try_parse_from(["meshgpu", "start"]).unwrap();
        match cli.command {
            Commands::Start { no_tofu, .. } => assert!(!no_tofu),
            _ => panic!("expected Start"),
        }
    }

    #[test]
    fn init_rotate_requires_yes() {
        // --rotate without --yes should be a clap error (the `requires` rule).
        assert!(Cli::try_parse_from(["meshgpu", "init", "--rotate"]).is_err());
    }

    #[test]
    fn init_rotate_with_yes_parses() {
        let cli = Cli::try_parse_from(["meshgpu", "init", "--rotate", "--yes"]).unwrap();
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
        let cli = Cli::try_parse_from(["meshgpu", "invite", "create"]).unwrap();
        match cli.command {
            Commands::Invite {
                action: InviteAction::Create { expires_hours, .. },
            } => assert_eq!(expires_hours, 1),
            _ => panic!("expected Invite::Create"),
        }
    }

    #[test]
    fn models_json_flag_parses() {
        let cli = Cli::try_parse_from(["meshgpu", "models", "--json"]).unwrap();
        match cli.command {
            Commands::Models { json, .. } => assert!(json),
            _ => panic!("expected Models"),
        }
    }

    #[test]
    fn peers_list_json_flag_parses() {
        let cli = Cli::try_parse_from(["meshgpu", "peers", "list", "--json"]).unwrap();
        match cli.command {
            Commands::Peers {
                action: PeersAction::List { json },
            } => assert!(json),
            _ => panic!("expected Peers::List"),
        }
    }

    #[test]
    fn unknown_subcommand_is_rejected() {
        assert!(Cli::try_parse_from(["meshgpu", "blah"]).is_err());
    }
}
