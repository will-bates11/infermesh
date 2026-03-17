mod handlers;
mod proxy;

use clap::Parser;
use meshgpu_core::ollama_client::OllamaClient;
use proxy::AppState;

#[derive(Parser)]
#[command(
    name = "meshgpu",
    about = "MeshGPU — Peer-to-peer inference sharing for local AI",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(clap::Subcommand)]
enum Commands {
    /// Start the OpenAI-compatible proxy server
    Proxy {
        /// Port to listen on
        #[arg(short, long, default_value = "8080")]
        port: u16,
        /// Host to bind to
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Ollama server URL
        #[arg(long, default_value = "http://localhost:11434")]
        ollama_url: String,
    },
    /// Check available models on the local Ollama instance
    Models {
        /// Ollama server URL
        #[arg(long, default_value = "http://localhost:11434")]
        ollama_url: String,
    },
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "meshgpu=info".parse().unwrap()),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Proxy {
            port,
            host,
            ollama_url,
        } => {
            let client = OllamaClient::new(&ollama_url);

            // Check Ollama connectivity
            match client.list_models().await {
                Ok(tags) => {
                    let model_count = tags.models.len();
                    eprintln!("Connected to Ollama at {ollama_url} ({model_count} models available)");
                    for m in &tags.models {
                        eprintln!("  - {}", m.name);
                    }
                }
                Err(e) => {
                    eprintln!("Warning: Could not connect to Ollama at {ollama_url}: {e}");
                    eprintln!("The proxy will start anyway — requests will fail until Ollama is available.");
                }
            }

            let state = AppState { ollama: client };
            let app = proxy::create_router(state);
            let addr = format!("{host}:{port}");

            eprintln!();
            eprintln!("MeshGPU proxy listening on http://{addr}/v1");
            eprintln!("Point your OpenAI-compatible tools at http://{addr}/v1");
            eprintln!();

            let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
            axum::serve(listener, app).await.unwrap();
        }
        Commands::Models { ollama_url } => {
            let client = OllamaClient::new(&ollama_url);
            match client.list_models().await {
                Ok(tags) => {
                    if tags.models.is_empty() {
                        println!("No models found. Pull a model with: ollama pull <model>");
                    } else {
                        println!("Available models:");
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
                    eprintln!("Error: Could not connect to Ollama at {ollama_url}: {e}");
                    std::process::exit(1);
                }
            }
        }
    }
}
