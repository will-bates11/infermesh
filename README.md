# InferMesh

[![CI](https://github.com/will-bates11/infermesh/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/will-bates11/infermesh/actions/workflows/ci.yml)
[![MSRV](https://img.shields.io/badge/MSRV-1.88-orange.svg)](https://github.com/will-bates11/infermesh/blob/main/Cargo.toml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

**Peer-to-peer mesh that routes LLM requests across your machines behind one OpenAI-compatible API.**

InferMesh puts the models running on all your machines behind a single OpenAI-compatible endpoint. Any application that speaks the OpenAI API can point at InferMesh and reach a model on whichever machine in the mesh can serve it; each request is routed as a whole to the best available peer - no central server, no cloud, no external API keys. It routes whole requests to one machine at a time; it does not combine several machines' compute on a single request (see [What InferMesh is (and isn't)](#what-infermesh-is-and-isnt)).

![Two machines, each running infermesh in front of Ollama, joined by an encrypted QUIC link](docs/images/overview.png)

## What InferMesh is (and isn't)

InferMesh is a **request-level router across your own machines**. It sends each whole request to the best peer that can serve the requested model, behind a single OpenAI-compatible endpoint, over a secure peer-to-peer transport. It can traverse common (cone) NATs without port forwarding via a built-in rendezvous / hole-punch path; symmetric NAT still needs WireGuard (see [Cross-network deployment](#cross-network-deployment)).

It is **not** a model-sharding system. It does not split one model's tensors across several machines (the approach of exo, llama.cpp RPC, or Petals). The practical consequence: the mesh can serve any model that fits on at least one peer and routes each request to the best such peer, but it cannot run a model larger than your single biggest machine.

If your goal is "share the models my machines can each already run, across all of them, securely," that is the sweet spot. If your goal is "combine several small GPUs to run one model none of them can hold alone," InferMesh is not that tool.

## Features

- **OpenAI-compatible API** - Drop-in replacement. Works with any client that speaks `/v1/chat/completions`, `/v1/completions`, `/v1/embeddings`, or `/v1/models`.
- **Peer-to-peer mesh** - No central server. Nodes discover each other via invite codes and communicate directly over QUIC.
- **End-to-end encrypted** - Mutual TLS with Ed25519 identity keys. Each connection is cryptographically pinned to the peer's public key.
- **Smart routing** - Requests are scored and routed to the best peer by latency, current load, failure rate, and what each peer currently holds in memory: a peer with the model already resident, on an accelerator, is preferred over one that would have to load it from disk. Failed requests automatically retry on alternative peers.
- **True streaming** - Token-by-token SSE streaming works through mesh relay, not buffered.
- **Persistent mesh** - Peers are saved to disk and automatically reconnected on restart.
- **Local-first** - Always tries the local backend first (Ollama by default, or any OpenAI-compatible server; see [Configuration](#configuration)). Routes to the mesh only when local can't serve the request: the model is not pulled locally, or the local backend is unreachable.
- **Prometheus metrics** - Request counters, latency histograms, and peer count at `/metrics`. Behind an admin-scoped API key when one is configured, since the endpoint labels counters with key names and peer names.
- **Web console** - A self-contained page at `/dashboard`, in three parts. **Chat** is a full client over the mesh: multi-turn conversations kept in the browser (grouped by day, searchable, renamable), streaming replies with markdown and syntax highlighting, per-conversation instructions, copy, regenerate, edit and resend, and a line under each reply giving the model, tokens generated, tokens per second, elapsed time, and where it ran when the node can tell. **Mesh** shows connected peers with their health, routing scores and traffic, what models are reachable and through which peer, and a live log of recent routing decisions. **Settings** adds and removes peers at runtime, shows this node's invite, and views and edits the trust policy. Open `http://localhost:8080/dashboard`, or just `http://localhost:8080`.

## Quick Start

### Prerequisites

- [Rust](https://rustup.rs/) 1.88 or later (stable; 2024 edition)
- [Ollama](https://ollama.com/) running locally with at least one model pulled, or another OpenAI-compatible server (see [Configuration](#configuration))
- To run the binary: the system's CA certificates (the `ca-certificates` package
  on Debian, Ubuntu and Alpine). Present on any ordinary desktop or server
  install; a minimal container image usually lacks them, and the daemon will
  not start without them

### Build

```bash
cargo build --release
```

The binary is at `target/release/infermesh` (or `infermesh.exe` on Windows).

### Install

To put `infermesh` on your `PATH`:

```bash
cargo install --path crates/infermesh-cli
```

This builds the release binary and copies it to `~/.cargo/bin/infermesh`.

Prebuilt binaries for Linux (x86_64), macOS (Apple silicon and Intel) and
Windows (x86_64) are attached to each
[release](https://github.com/will-bates11/infermesh/releases), as an archive
and as a raw binary with a `.sha256` and a detached Ed25519 `.sig`. A binary
installed that way updates itself with `infermesh self-update`. The Linux
binary needs glibc 2.28 or newer (Ubuntu 20.04, Debian 10, RHEL 8 and later).

Package managers install the same release binaries:

| Method | Install | Upgrade |
| --- | --- | --- |
| Homebrew (macOS, Linux x86_64) | `brew install will-bates11/infermesh/infermesh` | `brew upgrade infermesh` |
| Scoop (Windows) | `scoop bucket add infermesh https://github.com/will-bates11/scoop-infermesh`, then `scoop install infermesh` | `scoop update infermesh` |

A binary installed by a package manager is upgraded through it:
`infermesh self-update` refuses to replace it and prints the command to use.

### Docker

Run a node in a container. The image auto-generates a node identity on first
start, so a single command gets you a running proxy. Each release publishes a
multi-arch image (linux/amd64 and linux/arm64) to
`ghcr.io/will-bates11/infermesh`, tagged with the version; `latest` follows
stable releases:

```bash
docker run --rm -p 8080:8080 -p 9990:9990/udp \
  --add-host=host.docker.internal:host-gateway \
  -v infermesh-data:/home/infermesh/.infermesh \
  ghcr.io/will-bates11/infermesh:latest \
  start --host 0.0.0.0 --ollama-url http://host.docker.internal:11434
```

`--add-host` makes `host.docker.internal` resolve on Linux, where Docker Engine
does not define it; Docker Desktop already does.

To build the image from a checkout instead, run `docker build -t infermesh .`
and use `infermesh` as the image name.

Or with Compose (`docker compose up --build`), which wires the ports, a
persistent volume for `~/.infermesh`, and `host.docker.internal` for reaching an
Ollama backend on the host. See [`docker-compose.yml`](docker-compose.yml).

Mount a volume at `/home/infermesh/.infermesh` to persist the identity, saved
peers, and trust policy across restarts. The QUIC mesh port (`9990`) is UDP.
The daemon runs as an unprivileged user (uid 10001). A named volume, as in the
commands above, is set up with the right ownership automatically. If you bind
mount a host directory instead, make it writable by that uid first
(`chown 10001:10001 <dir>`), or the node cannot save its identity.

The image defines a health check (`infermesh health`), so `docker ps` shows
`healthy` once the node is answering and a service that depends on it can wait
with `depends_on: condition: service_healthy`. It reports that the node is
serving HTTP, not that its inference backend is reachable: a node whose backend
is down still routes to the mesh.

### Single node (local proxy only)

```bash
# Initialize node identity
infermesh init

# Start the proxy
infermesh start

# Use it
curl http://localhost:8080/v1/models
curl http://localhost:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"llama3.2:latest","messages":[{"role":"user","content":"Hello!"}]}'
```

### Two-node mesh

```bash
# === Machine A ===
infermesh init --name "machine-a"
infermesh start --port 8080 --mesh-port 9990

# Create an invite code (valid for 1 hour by default; use --expires-hours to extend)
infermesh invite create --addr <machine-a-ip>:9990
# Output: mesh3-Kne5ccS5LdR5FT...

# === Machine B ===
infermesh init --name "machine-b"
infermesh start --port 8081 --mesh-port 9991 --connect "mesh3-Kne5ccS5LdR5FT..."

# Now Machine B can access Machine A's models (and vice versa)
curl http://localhost:8081/v1/models
# Shows both local and mesh models
```

### Check mesh status

```bash
infermesh status --port 8080
```

```json
{
  "node_name": "machine-a",
  "scope": "admin",
  "mesh_active": true,
  "peer_count": 1,
  "total_mesh_requests": 47,
  "peers": [
    {
      "node_name": "machine-b",
      "addr": "192.168.1.50:9991",
      "fingerprint": "aapCSs3sYU7",
      "model_count": 2,
      "routing_score": 142,
      "metrics": {
        "successes": 47,
        "failures": 0,
        "active_requests": 0,
        "avg_latency_ms": 142,
        "consecutive_failures": 0
      },
      "accelerator": true,
      "loaded_models": ["mistral:latest"],
      "connected": true,
      "accepting_requests": true,
      "neighbors": [
        { "node_name": "machine-c", "fingerprint": "7HkQm2VxPdR", "public_key": "<64 hex characters>" }
      ]
    }
  ],
  "local_models": ["llama3.2:latest"],
  "mesh_models": [
    { "model": "mistral:latest", "peer": "machine-b" },
    { "model": "codellama:latest", "peer": "machine-b" }
  ],
  "recent_routes": [
    { "model": "mistral:latest", "peer": "machine-b", "score": 142, "ok": true, "unix_secs": 1795922181 }
  ]
}
```

This is the full view. With API keys configured it is served to an admin key;
an inference key gets a reduced view without the peer list. Every field is
described in [docs/API.md](docs/API.md#get-v1status).

## CLI Reference

Global flags available on all subcommands:

| Flag | Default | Description |
|------|---------|-------------|
| `--data-dir` | `~/.infermesh` | Directory for identity and peer data |
| `--debug` | off | Enable debug-level log output |

### `infermesh init`

Generate a node identity (Ed25519 keypair). Run once before starting.

| Flag | Description |
|------|-------------|
| `--name <NAME>` | Display name shown to peers (saved to `node_name.txt`) |
| `--rotate` | Replace the existing identity with a new one. The previous key is renamed to `identity.key.bak`. Requires `--yes`. Every peer that already trusts this node will need to re-add the new fingerprint. |
| `--yes` | Confirms a destructive operation. Required with `--rotate`. |

### `infermesh start`

Start the full daemon: HTTP proxy + mesh listener.

| Flag | Default | Description |
|------|---------|-------------|
| `--port` | `8080` | HTTP proxy port |
| `--host` | `127.0.0.1` | HTTP proxy bind address |
| `--mesh-port` | `9990` | QUIC mesh listener port |
| `--ollama-url` | `http://localhost:11434` | Ollama server URL |
| `--connect` | *(none)* | Invite code to connect to on startup |
| `--no-tofu` | off | Reject inbound peers whose key is not already trusted (disables invite redemption while set) |
| `--enable-directory` | off | Act as a rendezvous: accept directory REGISTER/LOOKUP traffic from connected peers |
| `--rendezvous` | *(none)* | Register this node with a rendezvous (a direct invite code) so other peers can discover it by public key. The node connects, registers, and re-registers in the background to stay findable. The rendezvous must run with `--enable-directory`. |
| `--lan-discovery` | off | Discover and auto-connect to peers on the local network via mDNS (zero-config same-LAN onboarding). Peers are admitted through the normal trust model (TOFU unless `--no-tofu`). See [docs/NETWORKING.md](docs/NETWORKING.md#zero-config-lan-auto-discovery-mdns). |

### `infermesh proxy`

Start HTTP proxy only (no mesh networking).

| Flag | Default | Description |
|------|---------|-------------|
| `--port` | `8080` | HTTP proxy port |
| `--host` | `127.0.0.1` | HTTP proxy bind address |
| `--ollama-url` | `http://localhost:11434` | Ollama server URL |

### API key for CLI commands

`status`, `models`, `models pull`, `peers add` and `peers list` talk to a running daemon over HTTP. If that daemon has `[auth]` configured they need a key, taken from the first of these that is set (`peers list` has no `--api-key` flag, so it starts at the second):

1. `--api-key <KEY>`.
2. The `INFERMESH_API_KEY` environment variable.
3. The key in this data directory's `infermesh.toml`: `[auth] api_key` if set, otherwise a named key with `scope = "admin"`, otherwise the first named key.

Prefer the environment variable or the config over the flag. A command-line argument is visible to other users of the machine in the process list for as long as the command runs, and is saved in shell history.

The third source means that on the machine running the node, `infermesh status` needs no key at all: anyone who can read that directory's config already has it. It is used only when the command is talking to that directory's own daemon. If you pass `--host` or `--port`, the target may be a different machine, so the config key is not sent and you must supply one with the flag or the environment variable.

### `infermesh invite create`

Generate an invite code for other nodes to connect.

| Flag | Default | Description |
|------|---------|-------------|
| `--addr` | `127.0.0.1:<mesh port>` | Address the invite tells a peer to dial. The default is loopback on this node's mesh port (the running daemon's, otherwise `[mesh] port`), which only works for a node on the same machine. With `--via-rendezvous`, the rendezvous peer's address (the redeemer looks up the real target there) |
| `--expires-hours` | `1` | Hours until the invite expires. At least 1 |
| `--via-rendezvous` | off | Emit a `mesh3r-` rendezvous-brokered invite. The redeemer connects to the rendezvous first, looks up this node's current address, then dials it directly. Requires the rendezvous peer to run with `--enable-directory` |

For a peer on another machine, set `--addr` to an address of this machine that the peer can reach, such as its LAN IP:

```bash
infermesh invite create --addr 192.168.1.100:9990
```

The code is printed on stdout and nothing else is, so `INVITE=$(infermesh invite create ...)` works. The address it advertises is printed on stderr. If that address is loopback, a warning says the invite only works on this machine and gives the `--addr` to use instead.

### `infermesh invite accept <CODE>`

Test-connect to a peer using an invite code (one-shot, not persistent).

### `infermesh models`

List the models you can actually use: the ones this node serves, plus the ones
reachable through mesh peers.

The mesh half is only known to a running daemon, so the command queries the
daemon first and falls back to the inference backend when none answers. A
backend-only listing says so, in both the human output and `--json`, rather
than presenting a local subset as the whole picture.

| Flag | Default | Description |
|------|---------|-------------|
| `--json` | off | Emit machine-readable JSON instead of a human-formatted list |
| `--host` | recorded, then `[proxy]` | Daemon host to query (see `--data-dir`, below) |
| `--port` | recorded, then `[proxy]` | Daemon port to query |
| `--api-key` | see below | API key to present if the daemon has auth configured. See [API key for CLI commands](#api-key-for-cli-commands) |
| `--local-only` | off | Skip the daemon and list only what the local backend serves |
| `--ollama-url` | `[ollama] url` | Backend URL to fall back to when no daemon answers |

`--json` reports which source answered and keeps the two halves apart:

```json
{
  "source": "daemon",
  "node_name": "node-a",
  "daemon_url": "http://127.0.0.1:8080",
  "local": [{ "name": "alpha", "parameter_size": "7B", "quantization": "Q4_0",
              "size": 4109865159, "modified_at": "2026-11-02T09:14:07Z" }],
  "mesh":  [{ "name": "beta",  "peer": "node-b" }],
  "models": [/* alias of `local`, for consumers of the original shape */]
}
```

`mesh` is `null` when the answer came from the backend, which cannot see the
mesh at all, and `[]` when a daemon answered and no mesh models are reachable.
`source` is `"daemon"` or `"backend"`. A mesh entry's `peer` is `null` when the
daemon answered an inference-scoped key, which is not told which peer serves a
model.

### `infermesh models pull <MODEL>`

Ask a node in the mesh to download/warm a model, streaming its pull progress. Runs through a local daemon (`infermesh start`), which relays the pull over the mesh. The node may be a connected peer or one hop past a connected peer, in which case the peer in between forwards the request and the progress.

A pull writes to the target's disk, so the target must grant this node the pull permission explicitly: on the target, `infermesh trust add <this node> --model <glob> --allow-pull`. The open default (`default_allow = true`) lets a peer run models and never lets it pull one. Without the grant the pull is refused with `403`.

```bash
infermesh models pull qwen2.5-coder --peer workshop-box
infermesh models pull qwen2.5-coder --peer ctsuGZShfHz   # by fingerprint, when two nodes share a name
infermesh models pull llama3.1:8b --anywhere
```

| Flag | Default | Description |
|------|---------|-------------|
| `--peer` | (none) | The node to pull on, by node name, fingerprint or full public key: a connected peer, or a node one hop past one (exclusive with `--anywhere`) |
| `--anywhere` | off | Pull on any one connected peer. Never reaches past a connected peer |
| `--host` | recorded, then `[proxy]` | Local daemon host (see [Which node these commands talk to](#which-node-these-commands-talk-to)) |
| `--port` | recorded, then `[proxy]` | Local daemon port |
| `--api-key` | see below | API key to present if the daemon has auth configured. See [API key for CLI commands](#api-key-for-cli-commands) |

### `infermesh status`

Query a running daemon's mesh state.

| Flag | Default | Description |
|------|---------|-------------|
| `--port` | recorded, then `[proxy]` | Port of the running daemon |
| `--host` | recorded, then `[proxy]` | Host of the running daemon |
| `--api-key` | see below | API key to present if the daemon has auth configured. See [API key for CLI commands](#api-key-for-cli-commands) |

### Which node these commands talk to

`status`, `models`, `models pull`, `peers add`, `peers list` and `health` reach
a daemon over HTTP. `infermesh start` (and `infermesh proxy`) record their listening address
in `daemon.json` inside the data directory, and these commands read it back, so
`--data-dir` selects the node on a host running several:

```bash
infermesh --data-dir ./node-b status     # queries node-b, wherever it is listening
infermesh --data-dir ./node-b models     # node-b's local models, and its mesh
```

Resolution order is the explicit flag, then the record, then `[proxy]` in
`infermesh.toml`. Passing `--host` or `--port` pins the address. If a command falls back to config and the node that answers is not the
one the data directory belongs to, it says so instead of letting the answer
pass as correct.

### `infermesh peers list`

List saved peers from `peers.json`. When a daemon is running and answers with
an admin view, each peer is followed by the nodes that peer says it is
connected to, which are the nodes `models pull --peer` can reach one hop out:

```
Saved peers (1):
  aapCSs3sYU7 -- hub (192.168.1.50:9990)
      7HkQm2VxPdR -- gpu-box (reported by hub)
```

That second level is the peer's own claim and is not verified. Without a
running daemon the saved peers are still listed, with a line saying the nodes
past them are not shown.

| Flag | Description |
|------|-------------|
| `--json` | Emit machine-readable JSON instead of a human-formatted list. Each peer carries `fingerprint`, `node_name`, `addr`, and the full `public_key` (64 hex characters). When a daemon answered, each peer also carries `neighbors` (`node_name`, `fingerprint`, `public_key` per node); the field is absent otherwise |

### `infermesh peers add <INVITE>`

Connect a running daemon to a new peer by invite, without a restart. The daemon dials and persists the peer just like `start --connect`, so there is no need to bounce a live node to grow the mesh.

```bash
infermesh peers add mesh3-...
```

| Flag | Default | Description |
|------|---------|-------------|
| `--host` | recorded, then `[proxy]` | Local daemon host (see [Which node these commands talk to](#which-node-these-commands-talk-to)) |
| `--port` | recorded, then `[proxy]` | Local daemon port |
| `--api-key` | see below | API key to present if the daemon has auth configured. See [API key for CLI commands](#api-key-for-cli-commands) |

### `infermesh peers remove <FINGERPRINT>`

Remove a saved peer by fingerprint.

### `infermesh health`

Check that the daemon is answering. Exits `0` if `GET /health` returns `200`
and non-zero otherwise, printing nothing on success and the reason on stderr
on failure. It needs no API key, because `/health` is outside the auth layer.

```bash
infermesh health && echo up
infermesh --data-dir ./node-b health     # the node in that data directory
```

| Flag | Default | Description |
|------|---------|-------------|
| `--host` | recorded address | Proxy host to probe. Defaults to the address `infermesh start` recorded in the data directory, then `[proxy]` in the config |
| `--port` | recorded port | Proxy port to probe |

This is the probe the container image uses. It is a liveness check: it says
the process is serving HTTP, and deliberately nothing about whether the local
inference backend is reachable, since restarting the node would not fix that.

### `infermesh trust`

Manage per-peer authorization for inbound relay requests, persisted to
`trust.toml` in the data directory. By default any connected peer may use any
model; a trust policy narrows that to explicit per-peer model grants with
optional rate limits and expiry. See [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md)
for the full model.

| Subcommand | Description |
|------------|-------------|
| `trust show` | Print the current policy parsed from `trust.toml` |
| `trust list` | List per-peer grants in a compact table |
| `trust add <PEER> --model <GLOB>...` | Grant a peer access to one or more model patterns (`*`, `llama*`, exact). Optional: `--rate <N>` (requests/minute cap), `--expires-hours <H>`, `--note <TEXT>`, `--allow-pull` (also let the peer make this node download those models with `models pull`; never implied otherwise) |
| `trust revoke <PEER>` | Deny a peer everything: rewrites their entry to deny-all, which overrides the default until the entry is removed |
| `trust remove <PEER>` | Delete a peer's entry, so the peer is judged by the default again. Undoes `trust add` and `trust revoke`; fails if the peer has no entry |
| `trust default --allow` / `--deny` | Set whether peers without an explicit grant are allowed |

```bash
# Allow one peer to use only llama models, capped at 60 requests/minute
# <peer> is a fingerprint or node name from `infermesh peers list`
infermesh trust add <peer> --model "llama*" --rate 60

# Refuse everyone without an explicit grant
infermesh trust default --deny
```

### `infermesh completions <SHELL>`

Print shell completions to stdout. Supported shells: `bash`, `zsh`, `fish`, `powershell`, `elvish`.

```bash
# Bash
infermesh completions bash > /etc/bash_completion.d/infermesh

# Zsh
infermesh completions zsh > "${fpath[1]}/_infermesh"

# Fish
infermesh completions fish > ~/.config/fish/completions/infermesh.fish
```

### `infermesh self-update`

Download the latest released binary for this platform from the project's
GitHub Releases, verify its sha256 (transit integrity) **and its Ed25519
signature against the public key embedded in the binary** (authenticity),
then replace the running executable in place.

| Flag | Description |
|------|-------------|
| `--check` | Report whether an update is available without installing it. |

The release workflow publishes human-friendly archives (`.tar.gz` /
`.zip`), raw binaries (`infermesh-linux-x86_64` etc.), and a detached
`.sig` signature for each raw binary. Self-update uses the raw binaries so
it never has to unpack archives. Restart any running daemon after updating
to pick up the new code.

Every download is checked against the release public key embedded in the
binary (`RELEASE_PUBLIC_KEY_HEX` in
`crates/infermesh-cli/src/self_update.rs`) before it is installed.
Self-update **fails closed**: a binary whose signature does not verify is
never installed, and a build with the key removed refuses to update at all.

Self-update is for binaries you installed yourself. A binary that a package
manager installed (Homebrew or Scoop; a winget install is recognized too, for
when that package is accepted) is upgraded through that package manager, and `self-update` refuses to replace it, naming the command to run
instead. The package manager keeps its own record of the installed version;
replacing the binary underneath it would leave that record wrong, and its next
upgrade could put an older binary back. `self-update --check` still reports
whether a newer release exists. A binary under `~/.cargo/bin` is not treated as
managed and can self-update.

### `infermesh --version`

Print the version and exit.

## API Reference

InferMesh exposes an OpenAI-compatible API. See [docs/API.md](docs/API.md) for the full reference.

### Endpoints

The Key column applies when API keys are configured; with none, every route is open.

| Method | Path | Key | Description |
|--------|------|-----|-------------|
| `GET` | `/health` | none | Health check (returns `"ok"`) |
| `GET` | `/metrics` | admin | Prometheus metrics (the key requirement can be turned off; see `[metrics] require_auth`) |
| `GET` | `/` | none | Redirects to `/dashboard` |
| `GET` | `/dashboard` | none | Self-contained web console (chat, mesh health, settings). The page holds no secrets; the API calls it makes need a key like any other client |
| `GET` | `/v1/models` | any | List available models (local + mesh), each with a `infermesh` catalog extension |
| `GET` | `/v1/models/{model}` | any | Retrieve one model from that listing |
| `POST` | `/v1/chat/completions` | any | Chat completion (streaming and non-streaming) |
| `POST` | `/v1/completions` | any | Text completion (streaming and non-streaming) |
| `POST` | `/v1/embeddings` | any | Generate embeddings (served locally; falls back to mesh peers when the model is not available locally or the local backend is unreachable) |
| `GET` | `/v1/status` | any | Mesh status, peer list, routing metrics. An inference key gets a reduced view |
| `POST` | `/v1/models/pull` | admin | Ask a node in the mesh to download/warm a model, streaming its progress |
| `POST` | `/v1/peers` | admin | Connect to a new peer by invite at runtime |
| `DELETE` | `/v1/peers/{fingerprint}` | admin | Disconnect and forget a peer at runtime |
| `POST` | `/v1/invite` | admin | Mint an invite code for this node |
| `GET` / `POST` | `/v1/trust` | admin | View or edit the per-peer trust policy (hot-reloaded) |

Each `/v1/models` entry carries a `infermesh` extension (ignored by plain OpenAI clients) describing which nodes can serve the model and its aggregated metadata, so a client can see the whole fleet's coverage and pick by capability:

```json
{ "id": "llava:7b", "object": "model", "owned_by": "ollama",
  "infermesh": { "providers": ["local", "mesh:studio-box"],
               "parameter_size": "7B", "family": "llava", "capabilities": ["vision"],
               "context_length": 4096 } }
```

A provider is `local`, `mesh:<node>` for a peer that serves the model itself, or `via:<node>` for a peer that can only forward the request a further hop. An inference-scoped key sees plain `mesh` in place of the last two, without the node name.

Routing is capability-aware: a chat request carrying an image is preferentially routed to a peer whose model advertises `vision`, falling back to name matching when no peer advertises the capability.

### Client compatibility

Any OpenAI-compatible client works. Examples:

```python
# Python (openai library)
from openai import OpenAI
client = OpenAI(base_url="http://localhost:8080/v1", api_key="not-needed")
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

## Cross-network deployment

If your nodes live on different networks (separate LANs, a home machine
and a colocated server, two offices), you have two options.

- **Built-in rendezvous / hole-punch.** Run one publicly reachable node
  with `--enable-directory`, register your other nodes against it with
  `--rendezvous`, and hand out `mesh3r-` invites (`invite create
  --via-rendezvous`). Peers then discover each other by public key and
  connect via QUIC simultaneous-open hole punching, with no port
  forwarding. This works through common (full-cone, restricted-cone,
  port-restricted) NATs. It does **not** traverse symmetric NAT
  (carrier-grade NAT, some corporate firewalls), which has no
  STUN/ICE-free fix.
- **WireGuard.** For symmetric NAT, stable addressing across changing
  ISP-assigned IPs, or keeping the mesh port off the public internet
  entirely, run WireGuard between the nodes and bind InferMesh to the
  WireGuard addresses.

The full recipe for both, with example configs, is in
[docs/DEPLOYMENT.md](docs/DEPLOYMENT.md).

## Architecture

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for a detailed system design document.

### Crate structure

```
crates/
  infermesh-cli/      CLI binary, HTTP server, request handlers
  infermesh-core/     Shared types, Ollama client, API translation
  infermesh-crypto/   Ed25519 identity, TLS certificates, invite codes
  infermesh-net/      QUIC transport, mesh management, relay protocol
```

### How routing works

1. Client sends a request to the local InferMesh proxy.
2. Proxy tries the local backend first (Ollama by default).
3. If local can't serve it (model not pulled, or the local backend is unreachable), it queries the mesh for peers that have the model.
4. Peers are ranked by routing score, lower being better: `latency + (active_load * 200) + lifetime_failure_penalty + (consecutive_failures * 500)`, plus 5000 if the peer reports the model is not currently loaded and 2000 if it reports nothing on an accelerator (weights configurable in `[mesh.routing]`). A peer that has not served a request yet is ranked at the median of those that have. A peer that serves the model itself is always tried before one that would forward the request a further hop.
5. Request is sent to the best peer via encrypted QUIC relay.
6. If that peer fails, the next-best peer is tried automatically.
7. Response streams back to the client in real-time.

## Configuration

InferMesh can be configured via CLI flags (recommended) or a TOML config file at `~/.infermesh/infermesh.toml`. See `infermesh.toml.example` for all options.

```toml
[proxy]
host = "127.0.0.1"
port = 8080

[ollama]
url = "http://localhost:11434"

[auth]
# api_key = "your-secret-key"  # Uncomment to require Bearer token auth

[mesh]
port = 9990
```

The local backend is Ollama by default. To serve from any OpenAI-compatible
server instead (vLLM, llama.cpp's `llama-server`, LM Studio and the like), add a
`[backend]` section with `kind = "openai"` and its `url`, plus an `api_key` if
the server wants one. `kind = "auto"` probes `localhost` ports 11434, 8000 and
8081 in that order and uses the first that answers. `--ollama-url` applies only
when the kind is `ollama`.

The example file also covers `[timeouts]`, `[cors]` (browser origins allowed to
call the API), `[metrics]` and the `[mesh.routing]` weights.

### Data directory

All persistent state is stored in `~/.infermesh/` (configurable with `--data-dir`):

```
~/.infermesh/
  identity.key       # 32-byte Ed25519 secret key (mode 0o600 on Unix)
  identity.key.bak   # The previous key, kept by infermesh init --rotate
  node_name.txt      # Display name (written by infermesh init --name)
  peers.json         # Saved peer connections for auto-reconnect
  infermesh.toml     # Optional config file
  trust.toml         # Per-peer trust policy (written by infermesh trust; absent until first used)
  rate_limiter.json  # Per-peer relay quota state, so a restart does not reset a peer's quota
  daemon.json        # Where the running daemon listens, read by the CLI commands that talk to it; removed on exit
  daemon.lock        # Held while a daemon runs, so a second one cannot start on the same directory
```

## Security

- **Ed25519 identity** - Each node has a unique cryptographic identity generated at init time.
- **Mutual TLS** - Both sides of every QUIC connection present certificates. The server verifies the client and vice versa.
- **Public key pinning** - Invite codes contain the peer's public key. Connections are rejected if the certificate does not match.
- **No central authority** - No certificate authority, no token server, no cloud dependency.
- **Transport encryption** - All mesh traffic is encrypted via QUIC (TLS 1.3).
- **Optional API auth** - Protect the HTTP API with a Bearer token via `[auth] api_key`, or define multiple named keys (`[[auth.keys]]`) for a shared node so usage is attributed per caller and each key can carry its own per-minute request quota. Named keys are limited to inference unless given `scope = "admin"`, so a key handed out to run completions cannot invite machines into the mesh, remove peers, or edit the trust policy.

See [docs/THREAT_MODEL.md](docs/THREAT_MODEL.md) for the full security model including what is and is not in scope, and [docs/PRIVACY.md](docs/PRIVACY.md) for what a node sends, to whom, and what it keeps.

## Building from Source

### Requirements

- Rust 1.88 or later (stable, 2024 edition, resolver v3). The repository
  pins `channel = "stable"` in `rust-toolchain.toml`, so `rustup` picks
  up the right toolchain automatically.
- On Windows with the GNU toolchain (`x86_64-pc-windows-gnu`): MinGW on `PATH`, for `dlltool` (ring crate dependency). The MSVC toolchain needs only the Visual Studio build tools.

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

If you get linker errors related to `ring` with the GNU toolchain on Windows:

```bash
# Add MinGW to PATH (adjust path for your installation)
export PATH="/path/to/mingw64/bin:$PATH"
cargo build --release
```

## Prebuilt Binaries

Each `v*.*.*` tag runs the release pipeline (`.github/workflows/release.yml`),
which builds binaries for Linux (x86_64, glibc 2.28 or newer), macOS (x86_64 and
aarch64) and Windows (x86_64) and attaches them to the
[release](https://github.com/will-bates11/infermesh/releases). For each platform
it publishes:

- an archive (`infermesh-linux-x86_64.tar.gz`, `infermesh-macos-aarch64.tar.gz`,
  `infermesh-macos-x86_64.tar.gz`, `infermesh-windows-x86_64.zip`) with a
  `.sha256` companion;
- the raw binary with its own `.sha256` and a detached Ed25519 `.sig`, which is
  what `infermesh self-update` downloads and verifies.

Signing uses the `INFERMESH_RELEASE_SIGNING_KEY` repository secret; the matching
public key is embedded as `RELEASE_PUBLIC_KEY_HEX` in
`crates/infermesh-cli/src/self_update.rs`. The workflow fails closed if the
secret is unset rather than publishing unsigned binaries.

## Benchmarks

The repo carries `criterion` benchmarks for the hot paths the recent perf work targeted:

```bash
# Routing scorer (called per-peer per-request)
cargo bench -p infermesh-net --bench routing_score

# NDJSON line splitter (4x duplicated streaming inner loop)
cargo bench -p infermesh --bench ndjson_lines

# Self-signed cert reconstruction (per-connection cost before the cache)
cargo bench -p infermesh-crypto --bench node_cert
```

The `node_cert` bench specifically demonstrates the gap between regenerating the cert via rcgen (the old per-connection cost) and reading it from the cached DER bytes (the current path).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for build setup, code style, and the pull request process.

## License

MIT
