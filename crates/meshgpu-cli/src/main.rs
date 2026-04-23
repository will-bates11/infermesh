mod handlers;
mod proxy;

use clap::Parser;
use meshgpu_core::capability::ModelCapability;
use meshgpu_core::config::Config;
use meshgpu_core::ollama_client::OllamaClient;
use meshgpu_crypto::identity::NodeIdentity;
use meshgpu_crypto::invite::InviteData;
use meshgpu_net::mesh::Mesh;
use proxy::AppState;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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
    about = "MeshGPU -- Peer-to-peer inference sharing for local AI",
    version
)]
struct Cli {
    /// Data directory (default: ~/.meshgpu)
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(clap::Subcommand)]
enum Commands {
    /// Initialize a new MeshGPU node (generate identity)
    Init {
        /// Node name (shown to peers)
        #[arg(long)]
        name: Option<String>,
    },
    /// Start the MeshGPU daemon (proxy + mesh listener)
    Start {
        /// HTTP proxy port (overrides meshgpu.toml)
        #[arg(short, long)]
        port: Option<u16>,
        /// HTTP proxy host (overrides meshgpu.toml)
        #[arg(long)]
        host: Option<String>,
        /// QUIC mesh port
        #[arg(long, default_value = "9990")]
        mesh_port: u16,
        /// Ollama server URL (overrides meshgpu.toml)
        #[arg(long)]
        ollama_url: Option<String>,
        /// Connect to a peer on start (invite code)
        #[arg(long)]
        connect: Option<String>,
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
}

#[derive(clap::Subcommand)]
enum InviteAction {
    /// Create an invite code for a peer
    Create {
        /// Override the advertised address (default: 127.0.0.1:9990)
        #[arg(long)]
        addr: Option<String>,
    },
    /// Accept a peer's invite code
    Accept {
        /// The invite code
        code: String,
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

#[tokio::main]
async fn main() {
    // Install rustls crypto provider (ring) explicitly since both ring
    // and aws-lc-rs may be pulled in transitively.
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider");

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "meshgpu=info".parse().unwrap()),
        )
        .init();

    let cli = Cli::parse();
    // Compute data_dir before destructuring cli.command to avoid partial-move issues.
    let data_dir = data_dir_of(&cli);
    let identity_path = data_dir.join("identity.key");

    match cli.command {
        Commands::Init { name: _ } => {
            if identity_path.exists() {
                let identity = NodeIdentity::load(&identity_path).unwrap();
                eprintln!("Identity already exists at {}", identity_path.display());
                eprintln!("  Fingerprint: {}", identity.fingerprint());
                return;
            }

            let identity = NodeIdentity::generate();
            std::fs::create_dir_all(&data_dir).unwrap();
            identity.save(&identity_path).await.unwrap();

            eprintln!("MeshGPU node initialized!");
            eprintln!("  Data dir: {}", data_dir.display());
            eprintln!("  Fingerprint: {}", identity.fingerprint());
            eprintln!();
            eprintln!("Next: `meshgpu start` to begin serving.");
        }

        Commands::Start {
            port,
            host,
            mesh_port,
            ollama_url,
            connect,
        } => {
            let config = Config::load_or_default(&data_dir);

            let port = port.unwrap_or(config.proxy.port);
            let host = host.unwrap_or(config.proxy.host);
            let ollama_url = ollama_url.unwrap_or(config.ollama.url);

            let identity = load_identity(&identity_path);
            eprintln!("Node fingerprint: {}", identity.fingerprint());

            let ollama_client = OllamaClient::new(&ollama_url);

            // Query Ollama for local models
            let local_models = match ollama_client.list_models().await {
                Ok(tags) => {
                    let count = tags.models.len();
                    eprintln!("Connected to Ollama ({count} models)");
                    tags.models
                        .iter()
                        .map(|m| {
                            eprintln!("  - {}", m.name);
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
                    eprintln!("Warning: Cannot reach Ollama at {ollama_url}: {e}");
                    Vec::new()
                }
            };

            // Determine node name from hostname
            let node_name = hostname::get()
                .map(|h| h.to_string_lossy().to_string())
                .unwrap_or_else(|_| "unknown".to_string());

            // Start mesh
            let mesh_bind: SocketAddr = format!("0.0.0.0:{mesh_port}").parse().unwrap();
            let mesh = Mesh::new(
                identity,
                mesh_bind,
                node_name,
                ollama_url.clone(),
                Some(data_dir),
            )
            .await
            .unwrap();
            mesh.update_capabilities(local_models).await;

            // Reconnect to saved peers
            mesh.reconnect_saved_peers().await;

            // Connect to specified peer if --connect provided
            if let Some(invite_code) = connect {
                let invite = InviteData::decode(&invite_code).unwrap_or_else(|e| {
                    eprintln!("Invalid invite code: {e}");
                    std::process::exit(1);
                });
                match mesh.connect_to_peer(&invite).await {
                    Ok(()) => eprintln!("Connected to peer at {}", invite.addr),
                    Err(e) => eprintln!("Warning: Failed to connect to peer: {e}"),
                }
            }

            let mesh = Arc::new(mesh);

            // Spawn mesh listener
            let mesh_listener = Arc::clone(&mesh);
            tokio::spawn(async move {
                mesh_listener.accept_connections().await;
            });

            // Spawn health monitor
            let mesh_health = Arc::clone(&mesh);
            tokio::spawn(async move {
                meshgpu_net::health::run_health_monitor(
                    mesh_health,
                    std::time::Duration::from_secs(30),
                )
                .await;
            });

            eprintln!("Mesh listening on 0.0.0.0:{mesh_port}");

            // Start HTTP proxy with mesh-aware state
            let state = AppState {
                ollama: ollama_client,
                mesh: Some(Arc::clone(&mesh)),
            };
            let app = proxy::create_router(state);
            let addr = format!("{host}:{port}");

            eprintln!();
            eprintln!("MeshGPU proxy listening on http://{addr}/v1");
            eprintln!("Generate an invite: meshgpu invite create");
            eprintln!();

            let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
            axum::serve(listener, app).await.unwrap();
        }

        Commands::Invite { action } => match action {
            InviteAction::Create { addr } => {
                let identity = load_identity(&identity_path);

                let advertise_addr: SocketAddr = addr
                    .unwrap_or_else(|| "127.0.0.1:9990".to_string())
                    .parse()
                    .unwrap_or_else(|_| {
                        eprintln!("Invalid address format. Use ip:port");
                        std::process::exit(1);
                    });

                let invite = InviteData {
                    addr: advertise_addr,
                    public_key: identity.public_key_bytes(),
                };

                let code = invite.encode().unwrap();
                println!("{code}");
            }
            InviteAction::Accept { code } => {
                let identity = load_identity(&identity_path);

                let invite = InviteData::decode(&code).unwrap_or_else(|e| {
                    eprintln!("Invalid invite code: {e}");
                    std::process::exit(1);
                });

                eprintln!("Connecting to peer at {}...", invite.addr);

                // Temporary mesh to do the connection test
                let mesh_bind: SocketAddr = "0.0.0.0:0".parse().unwrap();
                let node_name = hostname::get()
                    .map(|h| h.to_string_lossy().to_string())
                    .unwrap_or_else(|_| "unknown".to_string());

                let mesh = Mesh::new(
                    identity,
                    mesh_bind,
                    node_name,
                    "http://localhost:11434".to_string(),
                    None,
                )
                .await
                .unwrap();

                match mesh.connect_to_peer(&invite).await {
                    Ok(()) => {
                        eprintln!("Connected! Peer capabilities:");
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

            let client = OllamaClient::new(&ollama_url);
            match client.list_models().await {
                Ok(tags) => {
                    let count = tags.models.len();
                    eprintln!("Connected to Ollama ({count} models)");
                }
                Err(e) => {
                    eprintln!("Warning: Cannot reach Ollama at {ollama_url}: {e}");
                }
            }

            let state = AppState {
                ollama: client,
                mesh: None,
            };
            let app = proxy::create_router(state);
            let addr = format!("{host}:{port}");
            eprintln!("MeshGPU proxy listening on http://{addr}/v1");
            let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
            axum::serve(listener, app).await.unwrap();
        }

        Commands::Models { ollama_url } => {
            let client = OllamaClient::new(&ollama_url);
            match client.list_models().await {
                Ok(tags) => {
                    if tags.models.is_empty() {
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
            let url = format!("http://{host}:{port}/v1/status");
            let client = reqwest::Client::new();
            match client.get(&url).send().await {
                Ok(resp) => {
                    if resp.status().is_success() {
                        let status: serde_json::Value = resp.json().await.unwrap();
                        println!("{}", serde_json::to_string_pretty(&status).unwrap());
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
    }
}
