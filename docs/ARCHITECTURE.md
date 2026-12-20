# InferMesh Architecture

This document describes the internal architecture of InferMesh for contributors and anyone interested in how the system works.

---

## System Overview

InferMesh is a peer-to-peer system where each node runs:

1. **HTTP Proxy**: An axum web server exposing the OpenAI-compatible API
2. **QUIC Mesh Listener**: A Quinn QUIC endpoint for peer-to-peer communication
3. **Health Monitor**: A background task that detects dead peers, drops them from the active set, and keeps redialing every saved peer that is not connected

![Components of an InferMesh node: HTTP proxy, local backend client, mesh router and the QUIC endpoint](images/node-architecture.png)

---

## Crate Structure

The project is a Cargo workspace with four crates, each with a clear responsibility:

### `infermesh-core`

Shared types and client code with no networking logic.

| Module | Purpose |
|--------|---------|
| `openai_types.rs` | OpenAI API request/response types (serde) |
| `ollama_types.rs` | Ollama API request/response types (serde) |
| `translate.rs` | Conversion functions between OpenAI and Ollama formats |
| `ollama_client.rs` | HTTP client wrapping Ollama's REST API |
| `capability.rs` | `CapabilityMessage`: what a node advertises to peers |
| `peer_types.rs` | `PeerInfo` struct, `PeerStatus` enum |
| `config.rs` | TOML configuration structures |
| `backend.rs`, `backend_ollama.rs`, `backend_openai.rs` | The `Backend` trait the proxy and relay serve from, and its Ollama and OpenAI-compatible implementations |
| `trust.rs` | Per-peer trust policy (`trust.toml`) and the per-peer rate limiter |

### `infermesh-crypto`

Cryptographic primitives. No network I/O.

| Module | Purpose |
|--------|---------|
| `identity.rs` | Ed25519 keypair generation, loading, saving, fingerprinting |
| `certs.rs` | Self-signed X.509 certificate generation from Ed25519 keys |
| `invite.rs` | Invite code encoding/decoding (`mesh3-` / `mesh3r-` prefix, base58 over address family + IP + port + pubkey + expiry + checksum; older formats still decode) |
| `provenance.rs` | Signing and verifying the originator of a relayed request |

### `infermesh-net`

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
| `directory.rs` | Rendezvous directory: register, look up, and broker hole punches |
| `lan.rs` | mDNS discovery of peers on the local network |
| `routing_log.rs` | Recent routing decisions shown in `/v1/status` |
| `prom.rs` | Prometheus metrics for the mesh side |

### `infermesh-cli`

The binary crate: CLI commands and HTTP handlers.

| Module | Purpose |
|--------|---------|
| `main.rs` | CLI entry point (clap), command dispatch |
| `proxy.rs` | axum `Router` setup, `AppState` |
| `handlers/chat_completions.rs` | `/v1/chat/completions`: local + mesh routing with retry |
| `handlers/completions.rs` | `/v1/completions`: same pattern |
| `handlers/models.rs` | `/v1/models`: aggregates local models, models direct peers serve (`mesh:<node>`), and models reachable only through a forward (`via:<node>`) |
| `handlers/status.rs` | `/v1/status`: mesh state and metrics, reduced for inference-scoped keys |
| `handlers/embeddings.rs` | `/v1/embeddings`: local first, then mesh |
| `handlers/pull.rs`, `peers.rs`, `invite.rs`, `trust.rs` | Management routes (admin scope) |
| `handlers/metrics.rs`, `src/prom_metrics.rs` | `/metrics` |
| `handlers/dashboard/` | The web console and its static assets |
| `handlers/common.rs` | Shared error mapping for local and relay failures |
| `auth.rs` | API keys, scopes, per-key quotas and usage |
| `daemon.rs` | `daemon.json` record and the `daemon.lock` single-instance lock |
| `shutdown.rs` | Graceful shutdown of in-flight streams |
| `model_listing.rs` | `infermesh models` output |
| `self_update.rs` | `infermesh self-update` |

---

## Connection Lifecycle

### 1. Identity Creation (`infermesh init`)

```
Generate Ed25519 keypair (ed25519-dalek)
  → Save 32-byte secret key to ~/.infermesh/identity.key
  → Derive public key and base58 fingerprint
```

### 2. Node Startup (`infermesh start`)

```
Load config and identity from disk
Take the daemon.lock for the data directory (refuse to start if held)
Build the inference backend and list its models
Validate peers.json (a damaged file stops startup), load trust.toml
Create self-signed TLS certificate from Ed25519 key (rcgen)
Configure QUIC server with:
  - Mutual TLS (TrustedClientsVerifier: admits trusted keys, a key holding a
    30-second rendezvous-brokered punch grant, or any key while TOFU is on)
  - ALPN: "infermesh/1"
  - Keep-alive: 2s pings, 10s idle timeout
Bind QUIC endpoint on mesh-port
Trust the keys of saved peers; dial them in the background
Start accept_connections loop (background)
Start health_monitor loop (background, 30s interval)
Start capability refresh loop (background, 30s) and trust.toml reload loop (3s)
Start trusted-key reconcile loop (60s) and rate-limiter snapshot loop (10s)
Optional: --connect dial, --rendezvous registration, --enable-directory, --lan-discovery
Start axum HTTP server on port
Write daemon.json
```

Dialing saved peers does not hold up the HTTP server: the node serves local
models from the moment it starts.

### Shutdown

On Ctrl-C or SIGTERM the node stops taking new work and lets work in progress
finish:

```
Advertise accepting_requests = false to every peer; refuse new relay streams
Stop accepting HTTP connections
Wait up to [timeouts] shutdown_drain_secs (default 30; 0 skips the wait)
  for HTTP responses and relays already in flight
At the deadline, or on a second signal: end each remaining SSE stream with
  an "event: error" frame of type server_shutdown
Save peers.json, remove daemon.json, release daemon.lock
```

### 3. Peer Connection (outbound via invite)

```
Decode invite → (addr, public_key). A mesh3r- invite needs an open connection
  to the rendezvous already: over it the node sends RequestConnect, which returns
  the target's address and prompts the target to dial back (hole punch)
Build client TLS config with PeerKeyVerifier (pins expected public key)
QUIC connect to addr
Open bidirectional stream → exchange CapabilityMessage JSON
Store ConnectedPeer in peers map (keyed by public_key)
Save peers.json
```

### 4. Peer Connection (inbound)

```
Accept QUIC connection
Each bidirectional stream is classified by the "kind" in its first JSON line
(capability, relay, directory, punch_hint); unknown kinds are rejected
capability → capability exchange
  Extract peer's Ed25519 public key from their TLS certificate
  Exchange CapabilityMessage JSON
  From a key with no live entry: stores ConnectedPeer in peers map, trusts the
  key, and saves the peer under its advertised listen port;
  otherwise refreshes the peer's capabilities without resetting its metrics
relay → relay request
  Read RelayHeader (JSON line)
  Read request body
  Forward to the local backend
  Stream response back on QUIC stream
```

---

## Relay Protocol

The relay protocol is a simple framing over QUIC bidirectional streams:

![Relay protocol: header, body and FIN from the requesting node, then a response stream or a stream reset from the serving node](images/relay-sequence.png)

The exact framing:

```
Client → Server:
  Line 1: JSON RelayHeader {"method":"chat","stream":true,...}\n
  Remaining: JSON request body (Ollama format)
  FIN (close send direction)

Server → Client:
  NDJSON response (newline-delimited JSON objects from Ollama);
  an embed response is a single JSON object
  FIN (close send direction)

On failure, Server → Client:
  Stream reset with a code: 1 denied by trust policy, 2 rate limited,
  3 backend failed or node shutting down, 4 malformed request,
  5 pull not permitted (no allow_pull grant), 6 pull target unreachable
```

The caller maps those codes to `403`, `429`, `502`, `502`, `403` and `502`.

A relay request is capped at 32 MiB and a non-streaming relay response at
10 MiB. Capability, directory and punch-hint messages are capped at 64 KiB.
The capability message carries a protocol version (currently 1); a mismatch is
logged and the peers still connect.

Besides `method` and `stream`, the header carries `kind` (the stream
discriminator, `"relay"`) and an optional `request_id` for tracing a request
across nodes. The remaining fields carry request provenance and the
forwarding budget. All of them are optional on the wire, so a peer running an
older build still interoperates (its requests are simply judged as coming from
the peer on the connection, and are never forwarded onward):

| Field | Meaning |
|---|---|
| `origin` | Hex Ed25519 public key of the node that first issued the request |
| `origin_ts` | Unix seconds the originator signed at. A request more than 300 seconds out of step with the responder's clock is refused, so nodes need roughly synchronized clocks |
| `origin_sig` | Hex Ed25519 signature over the domain prefix `infermesh-relay-v1`, origin, timestamp, method, and SHA-256 of the body |
| `hops_remaining` | Forwards still permitted; each forward decrements it |
| `path` | Node keys the request has already traversed, used to prevent loops |

Supported methods:
- `"chat"` → forwarded to Ollama's `/api/chat`
- `"generate"` → forwarded to Ollama's `/api/generate`
- `"embed"` → forwarded to Ollama's `/api/embed` (embeddings fall back to mesh peers when the model is not available locally)
- `"pull"` → asks the peer's backend to download a model and streams its progress back. The body names the node that should hold the model; a node that receives a pull addressed to one of its direct peers forwards it there, under the same hop limit and loop guard as inference, and otherwise runs it if it is addressed to itself, or names no target and came straight from the originator. A forwarding node applies its own trust policy to the originator first. The target requires a grant for the signed originator with `allow_pull`, which the open default never supplies, and accepts at most 10 pulls a minute from one originator on top of the grant's own rate limit

The paths above are for the Ollama backend. A node configured with an OpenAI-compatible backend serves the same relay methods through the `Backend` trait; the relay wire format stays Ollama-shaped either way.

For streaming requests, the relay handler sends the response body incrementally as Ollama produces it: true end-to-end streaming with no buffering.

### Multi-hop forwarding

A node that receives a relay request for a model it does not have does not
immediately refuse. If the header still has hop budget left, it looks for a
peer that can serve the model, forwards the request there, and pipes the
response back unchanged. Spokes on a hub-and-spoke mesh can therefore reach
each other's models without being directly connected.

The same happens when the node's backend cannot be reached at all, so a node
with no backend can sit in the middle of a mesh purely as a relay. A backend
that was reached and then failed is not forwarded: the request may already
have run, so that error goes back to the caller. When no forward is possible
the caller gets the error the node saw locally.

Three properties keep this bounded and safe:

- **Budget.** `hops_remaining` starts at `DEFAULT_MAX_RELAY_HOPS` (2) and is
  decremented on every forward. At zero the request is answered locally or
  refused.
- **Loop prevention.** Each forwarder appends its own key to `path` and
  refuses to forward to any node already listed, so a request cannot revisit
  a node even if the topology has cycles.
- **Provenance.** The trust policy is evaluated against the *signed*
  originator, not against the peer on the connection. See
  [THREAT_MODEL.md](THREAT_MODEL.md) for why that distinction matters.

Refusals propagate with their reason intact: if the node two hops away denies
the request on its trust policy, the originator sees `403`, not a generic
relay failure.

### Reachable model catalogue

Capability messages carry a `reachable` list alongside the peer's own models:
the models that peer can reach through *its* peers, with a hop count. A node
merges those into its routing table so it can pick an indirect target, ordered
after all direct candidates and then by hop count and routing score. Entries
beyond the hop budget are dropped rather than advertised, so the
catalogue never suggests a route the budget cannot actually traverse.

Capability updates are re-broadcast whenever the advertised set changes, which
includes the case where a new peer connects and widens what this node can
reach.

The catalogue is filtered per recipient (**split horizon**): routes learned
from a peer are left out of what is advertised back to that peer. Otherwise
each pair of nodes accumulates a mutual route that cannot work, since its next
hop is the node being told about it. The hop budget and the `path` check stop
that from looping, but the request still burns a round trip, and the failure it
produces names the wrong node: a node whose own backend is down would ask a
peer for its own model and be told that peer's backend had failed. The
recipient is excluded from the walk rather than filtered out of the result, so
a next-best route through some other peer is still advertised.

The advertisement is also filtered by the trust policy. A peer is told only
about the models, reachable entries and loaded models it is allowed to use, and
a peer allowed nothing is sent an empty catalogue marked as not accepting
requests. A change to `trust.toml` re-broadcasts. This keeps the catalogue
honest; the check at request time remains the control.

Peers whose connection has closed, or that advertise that they are not
accepting requests (shutting down, or granting this node nothing), are left
out of routing, of the model listings, and of what this node advertises
onward.

### Neighbor list

The capability message also lists the nodes its sender is directly connected
to, each as a public key and a name, capped at 64 entries. The entry for the
recipient is left out, and nothing is listed for a recipient the sender's
trust policy does not admit. This is what lets a pull be addressed to a node
one hop out, and it is what `/v1/status` shows as a peer's `neighbors`. The
list is the peer's claim and is not verified.

---

## Routing Algorithm

A chat request that carries an image asks first for peers whose copy of the
model advertises the `vision` capability (inferred from the model's name and
family), and falls back to matching by name when none does.

### Request Flow

![Routing: try the local backend, then mesh peers in score order, retrying on failure](images/routing-flow.png)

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
`ScoreWeights` and are configurable per node via `[mesh.routing]` in the config:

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

Two further terms are added by the router rather than by the peer's own
metrics, because they depend on which model was asked for:

```
+ cold_model_penalty_ms (5000)   if the peer reports its resident models
                                 and the requested one is not among them
+ cpu_only_penalty_ms   (2000)   if the peer reports resident models and
                                 none have any bytes on an accelerator
```

Both are skipped entirely for a peer that reports no residency at all, which
covers every OpenAI-compatible backend and every node predating the field.
Silence means "cannot say", never "no GPU". They apply to peers that serve
the model themselves; a peer that would forward the request is not charged
them, since its own residency says nothing about the node behind it.

This means:
- **Fast peers** with low latency are preferred
- **Busy peers** with active requests are penalized (load balancing)
- **Unreliable peers** with high failure rates are deprioritized
- **Warm peers** holding the requested model in memory are preferred over
  peers that would have to load it from disk first
- **CPU-only peers** are deprioritized when a peer with an accelerator can
  serve the same model

### Ranking a peer with no history

Every term above is derived from completed requests, so a peer that has
completed none scores 0: the best value possible. Ranking it there would mean
the request after any peer joins goes to the peer we know least about, whatever
hardware it is on. Ranking it worst is the opposite mistake, since it would
never be chosen, never gain a measurement, and stay frozen out for the life of
the connection.

So an unmeasured peer is ranked at the **median** of the peers that do have
measurements, computed for that request within the direct candidates and,
separately, within the indirect ones. It beats the
worse half, which earns it a sample quickly, without displacing peers already
known to be good. Its residency penalties still apply on top, which is the
point: residency is known from the advertisement before the peer has served
anything, so a cold CPU-only peer that just connected does not look identical
to a warm one with a GPU.

When no candidate has any measurements they tie apart from any residency
penalties, and the shuffle that
precedes the sort decides the order.

---

## Security Model

### Threat model

InferMesh is designed for **trusted networks**: machines that you own or trust. The current security model protects against:

- **Eavesdropping**: All mesh traffic is encrypted (QUIC/TLS 1.3)
- **MITM**: Invite codes pin the peer's public key; connections are rejected if the key doesn't match
- **Impersonation**: Mutual TLS ensures both sides authenticate with their Ed25519 identity
- **Unauthorized HTTP API access**: Optional Bearer API-key auth (`[auth] api_key`, or named `[[auth.keys]]`, in `infermesh.toml`, enforced by the proxy's auth middleware) gates all `/v1/*` requests when configured. Named keys are scoped: `inference` by default, which covers completions, embeddings, the model list and a reduced `/v1/status`; `admin` for the management routes (invites, peers, trust, model pulls) and `/metrics`. The single `api_key` is always admin. A key without the scope gets `403`
- **Peer authorization / DoS from mesh peers**: A per-peer trust policy (`trust.toml`, `infermesh trust`) restricts which models a peer may relay, and a per-peer token-bucket rate limiter caps request rate; both are enforced on the relay path, the same policy filters what each peer is told this node offers, and the limiter's consumed-token state is snapshotted across restarts

Not currently protected against:
- Malicious peers sending harmful responses (content is relayed verbatim; no response validation)
- Peers that are trusted but misbehave within their granted models and rate cap
- The peer-discovery **directory** path is authenticated and rate-limited, but a compromised rendezvous can still influence which addresses peers dial (see THREAT_MODEL.md)

### Certificate flow

![A node certificate is derived from its Ed25519 key and checked by both sides of the QUIC handshake](images/certificate-derivation.png)

The server extracts the peer's Ed25519 public key from its certificate and checks it against the trusted-keys set. While trust-on-first-use is enabled (the default, so invites can be redeemed) an unknown key is admitted and remembered; with `--no-tofu` an unknown key is rejected, except one that this node's registered rendezvous has just brokered a connection for, which is admitted for 30 seconds and not remembered. The client verifies the server's certificate contains the expected public key (from the invite code).

---

## Data Storage

All persistent state lives in the data directory (`~/.infermesh/` by default):

```
~/.infermesh/
├── identity.key       # Raw 32-byte Ed25519 secret key (owner-only permissions)
├── peers.json         # Saved peer connections
├── infermesh.toml       # Optional daemon config ([proxy], [ollama], [backend], [auth], [cors], [mesh], [timeouts], [metrics])
├── trust.toml         # Optional per-peer authorization policy (infermesh trust)
├── rate_limiter.json  # Snapshotted per-peer rate-limiter state (survives restart)
├── daemon.json        # Where the running daemon is listening (written by start/proxy)
├── daemon.lock        # Held by the running daemon so a second one cannot start here
└── node_name.txt      # Display name set via `infermesh init --name`
```

### `identity.key`

Raw binary file containing the 32-byte Ed25519 secret key. The public key is derived from this at load time. No encryption at rest. The file is created owner-only (mode 0600 on Unix, an owner-only ACL on Windows).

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

A peer is added when it connects, and stays while it is offline so that it is dialed again: at startup, and by the health monitor every 30 seconds until it answers. An entry leaves the file only when the operator removes the peer (`infermesh peers remove`, `DELETE /v1/peers/{fingerprint}`).

### `daemon.json`

```json
{
  "host": "127.0.0.1",
  "port": 8081,
  "pid": 40213,
  "node_name": "node-b",
  "backend_url": "http://127.0.0.1:11435",
  "mesh_port": 9991
}
```

`mesh_port` is the UDP port the mesh listener bound to, which `infermesh invite
create` reads so an invite names the port actually in use. It is `null` for
`infermesh proxy`, which has no mesh.

Written by `infermesh start` and `infermesh proxy` once the HTTP listener has
bound, and removed on clean shutdown. It exists so the read-only commands can
resolve *which* daemon a data directory belongs to: `infermesh --data-dir <dir>
status` and `infermesh --data-dir <dir> models` (and likewise `models pull`,
`peers add` and `health`) query the address recorded here
rather than assuming `127.0.0.1:8080`. Without it, running several nodes on one
host meant those commands answered about whichever node held the default port.

A daemon only removes the record if the pid in it is its own.

An explicit `--host`/`--port` still wins. When either is given the address is
the operator's, so the recorded node name, pid and backend URL are dropped
rather than attached to an endpoint that may well be a different node.

A daemon that is killed outright leaves the file behind. Readers treat it as a
hint, not a fact: a connection failure against a recorded address says the
record may be stale and names the pid that wrote it.

### `daemon.lock`

A data directory hosts one daemon at a time. `infermesh start` and `infermesh
proxy` (when the data directory exists) take an exclusive advisory lock on this file before binding a port or
writing any state, and hold it until they exit. A second daemon pointed at the
same directory is refused, with the node name, pid and address of the one that
is running:

```
Error: a daemon is already running in the data directory /home/me/.infermesh (node "node-b", pid 40213, http://127.0.0.1:8081).
Stop it first, or use a different --data-dir.
```

Two daemons on one directory would be two live nodes presenting the same
identity key. Peers track connections by public key, so the pair would contend
for one slot on every peer; both would rewrite `peers.json` and
`rate_limiter.json` from their own view; and the second would replace
`daemon.json`, redirecting `status` and `models` to itself.

The lock is on the open file, not on the file existing and not on the recorded
pid. The operating system releases it when the process ends, however it ends,
so a daemon that was killed leaves the file behind without blocking the next
start, and a recycled pid is never mistaken for a live daemon. The file is
empty and can be deleted when no daemon is running. To run several nodes on one
machine, give each its own `--data-dir`.

---

## Dependencies

| Category | Crate | Version | Purpose |
|----------|-------|---------|---------|
| Runtime | tokio | 1.x | Async runtime |
| HTTP Server | axum | 0.8 | REST API framework |
| HTTP Client | reqwest | 0.13 | Ollama API client |
| QUIC | quinn | 0.11 | QUIC transport |
| TLS | rustls | 0.23 | TLS implementation (ring backend) |
| Certificates | rcgen | 0.14 | X.509 certificate generation |
| Crypto | ed25519-dalek | 3.x | Ed25519 signatures |
| Encoding | bs58 | 0.5 | Base58 for invite codes |
| Serialization | serde + serde_json | 1.x | JSON serialization |
| CLI | clap | 4.x | Command-line parsing |
| Logging | tracing | 0.1 | Structured logging |
| Streaming | async-stream | 0.3 | SSE stream construction |
| Errors | thiserror | 2.x | Error derive macros |
| Certificates | x509-parser | 0.18 | Reading the public key out of a peer's certificate |
| Hashing | sha2 | 0.11 | Request provenance and release checksums |
| Discovery | mdns-sd | 0.21 | LAN discovery |
| Metrics | prometheus | 0.14 | `/metrics` |
| Files | fs4 | 1.x | The `daemon.lock` file lock |
| Crypto | subtle | 2.x | Constant-time API key comparison |
