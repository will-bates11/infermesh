# MeshGPU

**Peer-to-peer mesh network for sharing GPU resources across machines for local LLM inference.**

MeshGPU lets you pool the GPU/compute of multiple machines into a single OpenAI-compatible API. Any application that works with the OpenAI API can point at MeshGPU and transparently access models running on any machine in the mesh — no central server, no cloud, no API keys to external services.

```
┌─────────────────────┐         QUIC/mTLS          ┌─────────────────────┐
│  Machine A          │◄──────────────────────────► │  Machine B          │
│  meshgpu :8080      │   Ed25519 peer identity     │  meshgpu :8081      │
│  Ollama → llama3.2  │   encrypted + pinned        │  Ollama → mistral   │
└─────────────────────┘                             └─────────────────────┘
        ▲                                                    ▲
        │  OpenAI-compatible API                             │
   Your app, IDE plugin,                                Your app
   Open WebUI, Continue, etc.
```

## Features

- **OpenAI-compatible API** — Drop-in replacement. Works with any client that speaks `/v1/chat/completions`, `/v1/completions`, or `/v1/models`.
- **Peer-to-peer mesh** — No central server. Nodes discover each other via invite codes and communicate directly over QUIC.
- **End-to-end encrypted** — Mutual TLS with Ed25519 identity keys. Each connection is cryptographically pinned to the peer's public key.
- **Smart routing** — Requests are scored and routed to the best peer by latency, current load, and failure rate. Failed requests automatically retry on alternative peers.
- **True streaming** — Token-by-token SSE streaming works through mesh relay, not buffered.
- **Persistent mesh** — Peers are saved to disk and automatically reconnected on restart.
- **Local-first** — Always tries local Ollama first. Only routes to the mesh when the model isn't available locally.

## Quick Start

### Prerequisites

- [Rust](https://rustup.rs/) (nightly, 2024 edition)
- [Ollama](https://ollama.com/) running locally with at least one model pulled

### Build

```bash
cargo build --release
```

The binary is at `target/release/meshgpu` (or `meshgpu.exe` on Windows).

### Single node (local proxy only)

```bash
# Initialize node identity
meshgpu init

# Start the proxy
meshgpu start

# Use it
curl http://localhost:8080/v1/models
curl http://localhost:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"llama3.2:latest","messages":[{"role":"user","content":"Hello!"}]}'
```

### Two-node mesh

```bash
# === Machine A ===
meshgpu init
meshgpu start --port 8080 --mesh-port 9990

# Create an invite code
meshgpu invite create
# Output: mesh-Kne5ccS5LdR5FT...

# === Machine B ===
meshgpu init
meshgpu start --port 8081 --mesh-port 9991 --connect "mesh-Kne5ccS5LdR5FT..."

# Now Machine B can access Machine A's models (and vice versa)
curl http://localhost:8081/v1/models
# Shows both local and mesh models
```

### Check mesh status

```bash
meshgpu status --port 8080
```

```json
{
  "node_name": "my-machine",
  "mesh_active": true,
  "peer_count": 1,
  "peers": [
    {
      "node_name": "friend-machine",
      "addr": "192.168.1.50:9990",
      "model_count": 3,
      "routing_score": 142,
      "metrics": {
        "successes": 47,
        "failures": 0,
        "active_requests": 0,
        "avg_latency_ms": 142
      }
    }
  ],
  "local_models": ["llama3.2:latest"],
  "mesh_models": [
    { "model": "mistral:latest", "peer": "friend-machine" },
    { "model": "codellama:latest", "peer": "friend-machine" }
  ]
}
```

## CLI Reference

### `meshgpu init`

Generate a node identity (Ed25519 keypair). Run once before starting.

| Flag | Default | Description |
|------|---------|-------------|
| `--data-dir` | `~/.meshgpu` | Directory for identity and peer data |

### `meshgpu start`

Start the full daemon: HTTP proxy + mesh listener.

| Flag | Default | Description |
|------|---------|-------------|
| `--port` | `8080` | HTTP proxy port |
| `--host` | `127.0.0.1` | HTTP proxy bind address |
| `--mesh-port` | `9990` | QUIC mesh listener port |
| `--ollama-url` | `http://localhost:11434` | Ollama server URL |
| `--connect` | *(none)* | Invite code to connect to on startup |
| `--data-dir` | `~/.meshgpu` | Data directory |

### `meshgpu proxy`

Start HTTP proxy only (no mesh networking).

| Flag | Default | Description |
|------|---------|-------------|
| `--port` | `8080` | HTTP proxy port |
| `--host` | `127.0.0.1` | HTTP proxy bind address |
| `--ollama-url` | `http://localhost:11434` | Ollama server URL |

### `meshgpu invite create`

Generate an invite code for other nodes to connect.

| Flag | Default | Description |
|------|---------|-------------|
| `--addr` | `127.0.0.1:9990` | Advertised address in invite |

For LAN use, set `--addr` to your machine's LAN IP:

```bash
meshgpu invite create --addr 192.168.1.100:9990
```

### `meshgpu invite accept <CODE>`

Test-connect to a peer using an invite code (one-shot, not persistent).

### `meshgpu models`

List locally available Ollama models.

### `meshgpu status`

Query a running daemon's mesh state.

| Flag | Default | Description |
|------|---------|-------------|
| `--port` | `8080` | Port of the running daemon |
| `--host` | `127.0.0.1` | Host of the running daemon |

## API Reference

MeshGPU exposes an OpenAI-compatible API. See [docs/API.md](docs/API.md) for the full reference.

### Endpoints

| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/health` | Health check (returns `"ok"`) |
| `GET` | `/v1/models` | List available models (local + mesh) |
| `POST` | `/v1/chat/completions` | Chat completion (streaming & non-streaming) |
| `POST` | `/v1/completions` | Text completion (streaming & non-streaming) |
| `GET` | `/v1/status` | Mesh status, peer list, routing metrics |

### Client compatibility

Any OpenAI-compatible client works. Examples:

```python
# Python (openai library)
from openai import OpenAI
client = OpenAI(base_url="http://localhost:8080/v1", api_key="unused")
response = client.chat.completions.create(
    model="llama3.2:latest",
    messages=[{"role": "user", "content": "Hello!"}]
)
```

```bash
# curl
curl http://localhost:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"llama3.2:latest","messages":[{"role":"user","content":"Hello!"}]}'

# Streaming
curl -N http://localhost:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"llama3.2:latest","messages":[{"role":"user","content":"Hello!"}],"stream":true}'
```

## Architecture

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for a detailed system design document.

### Crate structure

```
crates/
  meshgpu-cli/      CLI binary, HTTP server, request handlers
  meshgpu-core/     Shared types, Ollama client, API translation
  meshgpu-crypto/   Ed25519 identity, TLS certificates, invite codes
  meshgpu-net/      QUIC transport, mesh management, relay protocol
```

### How routing works

1. Client sends a request to the local MeshGPU proxy
2. Proxy tries the local Ollama instance first
3. If local fails (model not found), it queries the mesh for peers that have the model
4. Peers are ranked by routing score: `latency + (active_load * 200) + (failure_penalty)`
5. Request is sent to the best peer via encrypted QUIC relay
6. If that peer fails, the next-best peer is tried automatically
7. Response streams back to the client in real-time

## Configuration

MeshGPU can be configured via CLI flags (recommended) or a TOML config file:

```toml
# meshgpu.toml
[proxy]
host = "127.0.0.1"
port = 8080

[ollama]
url = "http://localhost:11434"
```

### Data directory

All persistent state is stored in `~/.meshgpu/` (configurable with `--data-dir`):

```
~/.meshgpu/
  identity.key    # 32-byte Ed25519 secret key
  peers.json      # Saved peer connections for auto-reconnect
```

## Security

- **Ed25519 identity** — Each node has a unique cryptographic identity generated at init time.
- **Mutual TLS** — Both sides of every QUIC connection present certificates. The server verifies the client and vice versa.
- **Public key pinning** — Invite codes contain the peer's public key. Connections are rejected if the certificate doesn't match.
- **No central authority** — No certificate authority, no token server, no cloud dependency.
- **Transport encryption** — All mesh traffic is encrypted via QUIC (TLS 1.3).

> **Note:** MeshGPU is currently designed for trusted networks (home, office, friends). There is no request-level authentication or rate limiting yet — any machine that can reach the HTTP port can make requests.

## Building from Source

### Requirements

- Rust nightly (2024 edition, resolver v3)
- On Windows with MSVC: MinGW may be needed for `dlltool` (ring crate dependency)

### Build

```bash
# Debug build
cargo build

# Release build
cargo build --release

# Run directly
cargo run -- start --port 8080
```

### Windows with MinGW

If you get linker errors related to `ring` on Windows:

```bash
# Add MinGW to PATH (adjust path for your installation)
export PATH="/path/to/mingw64/bin:$PATH"
cargo build --release
```

## License

MIT
