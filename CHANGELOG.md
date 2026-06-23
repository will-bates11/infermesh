# Changelog

All notable changes to MeshGPU are documented here.

---

## [Unreleased]

### Added

- Shell completions via `meshgpu completions <bash|zsh|fish|powershell|elvish>`.
- `--debug` flag to enable debug-level log output without setting `RUST_LOG`.
- `--expires-hours` option for `meshgpu invite create` (default: 24 hours). Invites now include an expiry timestamp by default.
- `node_name` field in `/v1/status` response now reflects the configured node name (from `meshgpu init --name` or `node_name.txt`) rather than the raw hostname.
- Peer hostnames received over the network are sanitized (control characters stripped, length capped at 64 characters) before being used in logs or displayed to users.
- `POST /v1/embeddings` now returns an OpenAI-format error body (`invalid_request_error`) when the request body is malformed, consistent with all other API endpoints.

### Changed

- Invite codes now use the `mesh2-` prefix and include an expiry timestamp and checksum byte by default. Legacy `mesh-` codes are still accepted.

### Fixed

- `/v1/status` `node_name` field now correctly reflects the name set via `meshgpu init --name` instead of always returning the system hostname.
- Directory service hardening: inbound directory operations (REGISTER / LOOKUP / RequestConnect) now require an authenticated client identity and are rate-limited per peer, closing a path that bypassed the relay trust policy and per-peer caps. REGISTER is bound to the requester's mTLS-verified key so a peer can no longer register an arbitrary victim key (registry poisoning). The directory registry is now pruned of expired entries on an interval and capped to a maximum number of live entries, bounding memory on long-running directory nodes.

### Removed

- Unused internal `find_peer_for_model` and `remove_peers` methods from the mesh networking layer.

---

## [0.1.0] - Phase 5 (Performance and Observability)

### Added

- Prometheus metrics endpoint at `/metrics` with HTTP request counters, latency histograms, and connected peer gauge.
- Embedding support (`POST /v1/embeddings`) backed by Ollama's embed API.
- Function calling / tool use pass-through in chat completions.
- Multimodal image support in chat completions (base64 data URIs).
- CORS configuration in `meshgpu.toml` (`[cors] allowed_origins`).
- Optional API key authentication (`[auth] api_key`).
- Per-peer routing metrics with exponential moving average latency, failure penalty, and active request load.
- Smart routing: requests are scored and sent to the best available peer; failed peers are retried automatically.

---

## [0.1.0] - Phase 4 (Smart Routing)

### Added

- Per-peer routing score based on latency, active requests, and failure rate.
- Automatic retry on peer failure with fallback to next-best peer.
- Health monitor that detects dead connections and attempts reconnection every 30 seconds.
- QUIC keep-alive (10-second ping interval, 5-minute idle timeout).

---

## [0.1.0] - Phase 3 (Persistent Multi-Node Mesh)

### Added

- Persistent peer storage in `~/.meshgpu/peers.json`.
- Auto-reconnect to saved peers on daemon startup.
- `meshgpu peers list` and `meshgpu peers remove` commands.
- `meshgpu start --connect` to connect to a peer on startup.
- Mesh streaming: token-by-token SSE streaming works through peer relay.

---

## [0.1.0] - Phase 2 (Two-Node Encrypted Mesh)

### Added

- QUIC/mTLS peer-to-peer transport with Ed25519 identity pinning.
- `meshgpu invite create` and `meshgpu invite accept` for pairing nodes.
- Capability exchange: nodes advertise available models on connect.
- Mesh fallback: requests for models not available locally are routed to mesh peers.

---

## [0.1.0] - Phase 1 (Local OpenAI Proxy)

### Added

- OpenAI-compatible HTTP proxy for local Ollama instances.
- `POST /v1/chat/completions` with streaming and non-streaming support.
- `POST /v1/completions` (legacy) with streaming and non-streaming support.
- `GET /v1/models` listing local Ollama models.
- `GET /health` health check.
- `meshgpu init`, `meshgpu start`, `meshgpu proxy`, `meshgpu models`, `meshgpu status` commands.
