# MeshGPU Architecture

This document describes the internal architecture of MeshGPU for contributors and anyone interested in how the system works.

---

## System Overview

MeshGPU is a peer-to-peer system where each node runs:

1. **HTTP Proxy**: An axum web server exposing the OpenAI-compatible API
2. **QUIC Mesh Listener**: A Quinn QUIC endpoint for peer-to-peer communication
3. **Health Monitor**: A background task that detects and removes dead peers

```
                    ┌──────────────────────────────────────────────┐
                    │                 MeshGPU Node                 │
                    │                                              │
   HTTP Clients ──► │  ┌──────────┐    ┌───────────┐              │
                    │  │  axum    │───►│  Ollama   │ (local)      │
                    │  │  proxy   │    │  Client   │              │
                    │  │  :8080   │    └───────────┘              │
                    │  │          │                                │
                    │  │          │──► ┌───────────────────┐       │
                    │  └──────────┘   │  Mesh Router      │       │
                    │                 │  (score + retry)   │       │
                    │                 └────────┬──────────┘       │
                    │                          │                   │
                    │  ┌──────────────────────┐│                   │
                    │  │  QUIC Endpoint :9990 ││                   │
                    │  │  ┌────────────────┐  ││                   │
  Mesh Peers ◄────►│  │  │ Relay Handler  │◄─┘│                   │
                    │  │  │ Cap Exchange   │   │                   │
                    │  │  │ Health Monitor │   │                   │
                    │  │  └────────────────┘   │                   │
                    │  └──────────────────────┘                    │
                    └──────────────────────────────────────────────┘
```

---

## Crate Structure

The project is a Cargo workspace with four crates, each with a clear responsibility:

### `meshgpu-core`

Shared types and client code with no networking logic.

| Module | Purpose |
|--------|---------|
| `openai_types.rs` | OpenAI API request/response types (serde) |
| `ollama_types.rs` | Ollama API request/response types (serde) |
| `translate.rs` | Conversion functions between OpenAI and Ollama formats |
| `ollama_client.rs` | HTTP client wrapping Ollama's REST API |
| `capability.rs` | `CapabilityMessage`: what a node advertises to peers |
| `peer_types.rs` | `PeerInfo`, `PeerStatus` enums |
| `config.rs` | TOML configuration structures |

### `meshgpu-crypto`

Cryptographic primitives. No network I/O.

| Module | Purpose |
|--------|---------|
| `identity.rs` | Ed25519 keypair generation, loading, saving, fingerprinting |
| `certs.rs` | Self-signed X.509 certificate generation from Ed25519 keys |
| `invite.rs` | Invite code encoding/decoding (base58 over IP + port + pubkey) |

### `meshgpu-net`

All peer-to-peer networking logic.

| Module | Purpose |
|--------|---------|
| `transport.rs` | QUIC client/server config with mutual TLS and keep-alive |
| `mesh.rs` | `Mesh` struct: peer map, connection handling, scored routing |
| `peer.rs` | Capability exchange protocol over bidirectional QUIC streams |
| `relay.rs` | Request relay: forward Ollama requests between peers |
| `metrics.rs` | `PeerMetrics`: atomic counters, EMA latency, scoring algorithm |
| `peers_file.rs` | Persistent peer storage (`peers.json`) |
| `health.rs` | Background health monitor loop |

### `meshgpu-cli`

The binary crate: CLI commands and HTTP handlers.

| Module | Purpose |
|--------|---------|
| `main.rs` | CLI entry point (clap), command dispatch |
| `proxy.rs` | axum `Router` setup, `AppState` |
| `handlers/chat_completions.rs` | `/v1/chat/completions`: local + mesh routing with retry |
| `handlers/completions.rs` | `/v1/completions`: same pattern |
| `handlers/models.rs` | `/v1/models`: aggregates local + mesh models |
| `handlers/status.rs` | `/v1/status`: mesh state and metrics |

---

## Connection Lifecycle

### 1. Identity Creation (`meshgpu init`)

```
Generate Ed25519 keypair (ed25519-dalek)
  → Save 32-byte secret key to ~/.meshgpu/identity.key
  → Derive public key and base58 fingerprint
```

### 2. Node Startup (`meshgpu start`)

```
Load identity from disk
Create self-signed TLS certificate from Ed25519 key (rcgen)
Configure QUIC server with:
  - Mutual TLS (TrustedClientsVerifier: admits trusted keys, or any key while TOFU is on)
  - ALPN: "meshgpu/1"
  - Keep-alive: 10s pings, 5min idle timeout
Bind QUIC endpoint on mesh-port
Load saved peers from peers.json
Attempt reconnection to each saved peer
Start accept_connections loop (background)
Start health_monitor loop (background, 30s interval)
Query Ollama for local models → update capabilities
Start axum HTTP server on port
```

### 3. Peer Connection (outbound via invite)

```
Decode invite → (addr, public_key)
Build client TLS config with PeerKeyVerifier (pins expected public key)
QUIC connect to addr
Open bidirectional stream → exchange CapabilityMessage JSON
Store ConnectedPeer in peers map (keyed by public_key)
Save peers.json
```

### 4. Peer Connection (inbound)

```
Accept QUIC connection
First bidirectional stream → handle capability exchange
  Extract peer's Ed25519 public key from their TLS certificate
  Exchange CapabilityMessage JSON
  Store ConnectedPeer in peers map
Subsequent streams → relay requests
  Read RelayHeader (JSON line)
  Read request body
  Forward to local Ollama
  Stream response back on QUIC stream
```

---

## Relay Protocol

The relay protocol is a simple framing over QUIC bidirectional streams:

```
Client → Server:
  Line 1: JSON RelayHeader {"method":"chat","stream":true}\n
  Remaining: JSON request body (Ollama format)
  FIN (close send direction)

Server → Client:
  NDJSON response (newline-delimited JSON objects from Ollama)
  FIN (close send direction)
```

Supported methods:
- `"chat"` → forwarded to Ollama's `/api/chat`
- `"generate"` → forwarded to Ollama's `/api/generate`
- `"embed"` → forwarded to Ollama's `/api/embed` (embeddings fall back to mesh peers when the model is not available locally)

For streaming requests, the relay handler sends the response body incrementally as Ollama produces it: true end-to-end streaming with no buffering.

---

## Routing Algorithm

### Request Flow

```
Client Request
    │
    ▼
Try Local Ollama
    │
    ├── Success → Return response
    │
    ▼
Query Mesh for model
    │
    ├── No peers → Return 404
    │
    ▼
Sort peers by score (ascending)
    │
    ▼
For each peer (best first):
    │
    ├── Start RequestGuard (tracks timing + increments active count)
    ├── Send relay request
    │   ├── Success → record_success(guard), return response
    │   └── Failure → record_failure(guard), try next peer
    │
    ▼
All peers failed → Return last error
```

### Scoring

Each peer maintains atomic metrics:

| Metric | Type | Update |
|--------|------|--------|
| `successes` | counter | +1 on successful response |
| `failures` | counter | +1 on connection/relay error |
| `active_requests` | gauge | +1 on start, -1 on complete |
| `avg_latency_ms` | EMA | Updated with 0.3 weight on each success |
| `consecutive_failures` | counter | +1 on each failure, reset to 0 on success |

Score formula (lower = better). The multipliers are the default
`ScoreWeights` and are configurable per node via the `[mesh]` config:

```
score = avg_latency_ms
      + (active_requests * 200)
      + lifetime_failure_penalty
      + (consecutive_failures * 500)

lifetime_failure_penalty = if (successes + failures) > 0 {
    (failures * 1000) / (successes + failures)
} else {
    0
}
```

The `consecutive_failures` term sharply deprioritizes a peer that is
failing right now (its streak resets to 0 on the next success), while
the lifetime term reflects its long-run reliability.

This means:
- **Fast peers** with low latency are preferred
- **Busy peers** with active requests are penalized (load balancing)
- **Unreliable peers** with high failure rates are deprioritized
- **New peers** with no history start at score 0 (given a chance)

---

## Security Model

### Threat model

MeshGPU is designed for **trusted networks**: machines that you own or trust. The current security model protects against:

- **Eavesdropping**: All mesh traffic is encrypted (QUIC/TLS 1.3)
- **MITM**: Invite codes pin the peer's public key; connections are rejected if the key doesn't match
- **Impersonation**: Mutual TLS ensures both sides authenticate with their Ed25519 identity
- **Unauthorized HTTP API access**: Optional Bearer API-key auth (`[auth] api_key` in `meshgpu.toml`, enforced by the proxy's auth middleware) gates all `/v1/*` requests when configured
- **Peer authorization / DoS from mesh peers**: A per-peer trust policy (`trust.toml`, `meshgpu trust`) restricts which models a peer may relay, and a per-peer token-bucket rate limiter caps request rate; both are enforced on the relay path and the limiter's consumed-token state is snapshotted across restarts

Not currently protected against:
- Malicious peers sending harmful responses (content is relayed verbatim; no response validation)
- Peers that are trusted but misbehave within their granted models and rate cap
- The peer-discovery **directory** path is authenticated and rate-limited, but a compromised rendezvous can still influence which addresses peers dial (see THREAT_MODEL.md)

### Certificate flow

```
Ed25519 SigningKey
    │
    ▼
rcgen generates X.509 cert:
  - Subject CN: "meshgpu-{fingerprint}"
  - SAN: "meshgpu.local"
  - Key: Ed25519 (PKCS8 v2, RFC 8410)
  - Self-signed
    │
    ▼
Used in QUIC handshake (rustls):
  Server: TrustedClientsVerifier (checks key against the trusted set;
          admits any key only while TOFU / accept_any is on)
  Client: PeerKeyVerifier (rejects if key != expected)
```

The server extracts the peer's Ed25519 public key from its certificate and checks it against the trusted-keys set. While trust-on-first-use is enabled (the default, so invites can be redeemed) an unknown key is admitted and remembered; with `--no-tofu` an unknown key is rejected. The client verifies the server's certificate contains the expected public key (from the invite code).

---

## Data Storage

All persistent state lives in the data directory (`~/.meshgpu/` by default):

```
~/.meshgpu/
├── identity.key       # Raw 32-byte Ed25519 secret key (owner-only permissions)
├── peers.json         # Saved peer connections
├── meshgpu.toml       # Optional daemon config ([proxy], [ollama], [backend], [auth], [cors], [mesh])
├── trust.toml         # Optional per-peer authorization policy (meshgpu trust)
├── rate_limiter.json  # Snapshotted per-peer rate-limiter state (survives restart)
└── node_name.txt      # Display name set via `meshgpu init --name`
```

### `identity.key`

Raw binary file containing the 32-byte Ed25519 secret key. The public key is derived from this at load time. No encryption at rest (the file permissions should be restricted).

### `peers.json`

```json
{
  "peers": [
    {
      "addr": "192.168.1.50:9990",
      "public_key": [/* 32 bytes as JSON array */],
      "node_name": "friend-machine"
    }
  ]
}
```

Updated after every peer connect/disconnect. Loaded at startup for auto-reconnection.

---

## Dependencies

| Category | Crate | Version | Purpose |
|----------|-------|---------|---------|
| Runtime | tokio | 1.x | Async runtime |
| HTTP Server | axum | 0.8 | REST API framework |
| HTTP Client | reqwest | 0.12 | Ollama API client |
| QUIC | quinn | 0.11 | QUIC transport |
| TLS | rustls | 0.23 | TLS implementation (ring backend) |
| Certificates | rcgen | 0.13 | X.509 certificate generation |
| Crypto | ed25519-dalek | 2.x | Ed25519 signatures |
| Encoding | bs58 | 0.5 | Base58 for invite codes |
| Serialization | serde + serde_json | 1.x | JSON serialization |
| CLI | clap | 4.x | Command-line parsing |
| Logging | tracing | 0.1 | Structured logging |
| Streaming | async-stream | 0.3 | SSE stream construction |
| Errors | thiserror | 2.x | Error derive macros |
