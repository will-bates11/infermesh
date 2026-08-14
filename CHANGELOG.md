# Changelog

All notable changes to MeshGPU are documented here.

---

## [Unreleased]

### Added

- Model context length in the capability catalog. Each model's maximum context window (tokens) now rides the peer capability exchange and appears in the `/v1/models` `meshgpu` extension as `context_length`, so a client can see how large a window each node's model offers. It is read once per local model from Ollama's `/api/show` (`<arch>.context_length` in `model_info`) and cached in the backend, so `/api/tags` and `/v1/models` stay cheap. OpenAI-compatible backends that do not expose it, and older peers that predate the field, simply report no context length (backward-compatible via `serde(default)`).
- Multi-user HTTP API authentication. In addition to the single `[auth] api_key`, the proxy now accepts multiple named keys (`[[auth.keys]]` with `name`, `key`, and an optional `rate_per_minute`), so a node shared by several people can tell callers apart. Each request and its token usage are attributed to the matching key: per-key admitted-request and prompt/completion token totals appear in `/v1/status` (`auth_keys`) and in the `meshgpu_http_requests_by_key_total` and `meshgpu_http_tokens_by_key_total` Prometheus counters (labeled by key name, and by status / token kind respectively). Token attribution covers the streaming and non-streaming chat, completion, and embedding paths, including mesh-relayed requests. A key with `rate_per_minute` set is throttled by a per-key token-bucket limiter (mirroring the per-peer relay limiter) that returns `429` when the quota is exceeded. The single `api_key` form is unchanged and is treated internally as a key named `default`; token comparison remains constant-time and is now performed against every configured key so timing does not reveal which key matched.
- Web dashboard at `GET /dashboard`: a self-contained HTML/CSS/JS page (no external dependencies) that polls `/v1/status` and shows the connected peers with their addresses, model counts, routing scores, and per-peer success/failure/latency metrics; the merged model list; and a live log of recent mesh routing decisions (which peer served which model, at what score, and whether it succeeded). The page is served unauthenticated (it holds no secrets) and prompts for the API key when the `/v1/status` data it fetches returns 401. Recent routing decisions are also exposed as a `recent_routes` array on `/v1/status`.
- Capability-aware routing and a cross-mesh model catalog. The peer capability exchange now carries structured per-model metadata (`family` and a `capabilities` list such as `["vision"]`, inferred from the model name/family), so routing can select by requirement rather than name alone: a chat request carrying an image is preferentially routed to a peer whose model advertises `vision`, falling back to name matching when none do (older peers / unpopulated metadata still route). `/v1/models` now returns a `meshgpu` extension per entry listing which nodes serve the model (`local` / `mesh:<node>`) and the aggregated `parameter_size` / `quantization` / `family` / `capabilities`, giving clients a view of the whole fleet's coverage; plain OpenAI clients ignore the extra field. Both the capability fields and the catalog are backward-compatible on the wire.
- Opt-in LAN peer discovery over mDNS/DNS-SD (`meshgpu start --lan-discovery`). A node advertises its mesh endpoint as a `_meshgpu._udp.local.` service whose TXT record carries its Ed25519 public key, browses for the same, and auto-dials any peer it finds, removing the find-IP-and-copy-invite step for same-network onboarding. Discovered peers are admitted through the existing trust model (trust-on-first-use unless `--no-tofu`) and the dial pins the advertised public key over mTLS, so discovery surfaces candidates but grants no trust of its own. Off by default; intended for trusted LANs.
- Container distribution: a multi-stage `Dockerfile`, `.dockerignore`, and `docker-compose.yml`. The image builds the release binary, runs as an unprivileged user, auto-generates a node identity on first `start` (so a single `docker run` works), exposes the HTTP API (8080/tcp) and QUIC mesh port (9990/udp), and persists `~/.meshgpu` via a volume. Registry publishing automation and package-manager installs (Homebrew, Scoop/winget) are tracked as follow-ups.
- Crate publish metadata (per-crate `description`, inherited `license`/`repository`/`homepage`, and versioned internal path deps) so the workspace can be published to crates.io and `cargo install meshgpu` works.
- Shell completions via `meshgpu completions <bash|zsh|fish|powershell|elvish>`.
- `--debug` flag to enable debug-level log output without setting `RUST_LOG`.
- `--expires-hours` option for `meshgpu invite create` (default: 1 hour). Invites now include an expiry timestamp by default.
- `node_name` field in `/v1/status` response now reflects the configured node name (from `meshgpu init --name` or `node_name.txt`) rather than the raw hostname.
- Peer hostnames received over the network are sanitized (control characters stripped, length capped at 64 characters) before being used in logs or displayed to users.
- `POST /v1/embeddings` now returns an OpenAI-format error body (`invalid_request_error`) when the request body is malformed, consistent with all other API endpoints.
- `meshgpu start --rendezvous <invite>` registers the node with a rendezvous so other peers can discover it by public key and broker hole-punched connections to it. The node connects, registers, and keeps the registration refreshed in the background. This wires the registrant side of directory discovery that previously existed only in tests, and is what lets a node accept brokered `PunchHint`s under the hardened trust model.

### Changed

- Invite codes now use the `mesh2-` prefix and include an expiry timestamp and checksum byte by default. Legacy `mesh-` codes are still accepted.

### Security

- Bumped `quinn-proto` to 0.11.16 to pick up the fix for RUSTSEC-2026-0185, a high-severity remote memory-exhaustion flaw in QUIC out-of-order stream reassembly. Because a MeshGPU node exposes its QUIC endpoint to peers, a connected peer could otherwise drive unbounded reassembly buffering. Also bumped `crossbeam-epoch` to 0.9.20 (RUSTSEC-2026-0204, invalid pointer dereference) and `anyhow` to 1.0.104 (RUSTSEC-2026-0190, `Error::downcast_mut` unsoundness). Lockfile-only; no API or behavior change.

### Fixed

- `/v1/status` `node_name` field now correctly reflects the name set via `meshgpu init --name` instead of always returning the system hostname.
- `self-update`'s newer-version check now uses full semver precedence (via the `semver` crate) instead of comparing only the first three numeric components. A pre-release (`0.2.0-rc1`) previously compared equal to its release (`0.2.0`), so a user on an rc was told they were up to date when the stable shipped. Pre-releases are now correctly ordered below their release, and a malformed release tag is treated as "not newer" rather than silently defaulting its components to 0.
- Invite codes now cover the format prefix in their checksum. The `mesh3-`/`mesh3r-` discriminator lived only in the prefix, so a one-character typo flipping the two passed the (payload-only) checksum and silently reinterpreted a direct invite's address as a rendezvous directory (or vice versa). The discriminator is now folded into the checksum, so a flipped prefix fails with the "possible typo" error. Existing direct `mesh3-` codes are byte-for-byte unchanged.
- `meshgpu_core::trust::hex_decode_32` no longer panics on 64-byte multibyte UTF-8 input. It validated byte length but then sliced 2-byte windows, which could land on a non-char boundary and panic; it now rejects non-ASCII input up front (reachable from `meshgpu trust add` operator input).
- `peers.json` writes now stage to a per-process, per-call temp file (`peers.json.tmp.<pid>.<seq>`) instead of a fixed `peers.tmp`. The fixed name let an out-of-process writer (the daemon's debounced saver and a concurrent `meshgpu peers remove`) clobber each other's staging file and rename a partial file into place; unique names keep each writer's staging file private so the atomic-rename guarantee holds.
- `usage.total_tokens` is now computed with `saturating_add` instead of `u32 + u32`. On the mesh path the prompt/eval counts come from a remote peer, so two large values could overflow, panicking the streaming task in debug builds and silently wrapping in release (which does not enable `overflow-checks`).
- Inbound mesh streams are no longer buffered up to 32 MiB before being classified. The dispatcher used to drain every accepted stream with a 32 MiB cap and then decide its kind, so a connected peer could force large allocations using the cheap control streams (capability / directory / punch_hint) that carry only a tiny JSON line. Streams are now read incrementally and classified on the first line: only relay requests get the 32 MiB budget; control streams are capped at 64 KiB.
- The in-memory trusted-key set is now revocable without a daemon restart. It was insert-only (TOFU and outbound admissions accumulated and were never removed), so `meshgpu peers remove` and a switch to `--no-tofu` had no effect on an already-admitted key until restart, and the set grew unbounded. A background task now reconciles it against the authoritative sources (peers saved in `peers.json` plus keys backing active connections) on an interval, so a removed-and-disconnected key stops passing the verifier within one cycle while live connections are never de-trusted mid-session.
- On Unix, the Ed25519 private identity key (`identity.key`) is no longer briefly world-readable. It was written with the umask default and `chmod 0o600`-ed afterwards, leaving a race window; it is now staged in an `O_CREAT | O_EXCL` temp file created with mode `0o600` and atomically renamed into place. The `--rotate` backup (`identity.key.bak`) inherits the tightened permissions via rename. (Owner-only ACL hardening on Windows is still tracked in #10.)
- The health monitor no longer deletes a peer that reconnected between the monitor's snapshot and its removal. Eviction is now conditional on the stored connection still being the specific dead one (matched by `stable_id`), so a concurrent inbound reconnect under the same key is left intact instead of being dropped until the next health cycle.
- Config loading now fails **closed**. A malformed `meshgpu.toml` previously fell back to `Config::default()` (no API key, permissive CORS), so a typo could silently bring a node up unauthenticated; `Config::load` now returns an error and the daemon exits non-zero instead. The `[proxy]` and `[ollama]` sections (and their fields) are now `#[serde(default)]`, so a partial config merges over defaults rather than being rejected wholesale and reverting unrelated settings like `[auth]`.
- Trust-policy loading now fails **closed** for the same reason: a malformed `trust.toml` previously fell back to the open allow-all default, silently undoing an operator's per-peer restrictions. `TrustPolicy::load` now returns an error on a present-but-malformed file (a missing file still yields the open default by design).
- Directory service hardening: inbound directory operations (REGISTER / LOOKUP / RequestConnect) now require an authenticated client identity and are rate-limited per peer, closing a path that bypassed the relay trust policy and per-peer caps. REGISTER is bound to the requester's mTLS-verified key so a peer can no longer register an arbitrary victim key (registry poisoning). The directory registry is now pruned of expired entries on an interval and capped to a maximum number of live entries, bounding memory on long-running directory nodes.
- Hole-punch hint hardening: a `PunchHint` is now honored only when pushed over a connection from a peer the node registered with as a rendezvous (`Mesh::register_with_rendezvous`), instead of from any already-connected peer. The brokered requester is admitted through a short-lived, self-expiring grant rather than being inserted permanently into the trusted-keys set, so a failed or unused punch no longer widens the `--no-tofu` allowlist. Hints from a remote rendezvous that point at loopback, unspecified, or link-local addresses are rejected to prevent SSRF-style forced dials at internal services.
- `meshgpu self-update` now verifies a detached Ed25519 signature over the downloaded binary against a release public key embedded at build time, in addition to the existing sha256 check. The signature is the authenticity gate (the sha256 only proves transit integrity and travels through the same channel as the binary). Builds with no embedded release key fail closed instead of installing an unverifiable binary. Download URLs are now required to be `https` on a GitHub host allowlist, and the HTTP client rejects redirects that downgrade to `http` or leave the allowlist. The release workflow signs each raw binary, publishes a `.sig` companion, runs the signing/publish step with least-privilege `contents: write` scope, and pins all third-party actions to commit SHAs (with Dependabot configured to keep them current).
- Streaming requests that ask for usage (`stream_options.include_usage: true`) now report real token counts through the OpenAI-compatible backend instead of always zero. The flag is forwarded upstream (the request structs previously had no `stream_options` field), and the streamed terminal line is deferred to `[DONE]`/stream end so the usage-only chunk OpenAI emits *after* `finish_reason` is folded into the token counts.
- `tool_choice` is no longer silently ignored: it is carried through the translation path and forwarded to OpenAI-compatible backends (the native Ollama backend has no equivalent and ignores it, now documented).
- A prior assistant turn's `tool_calls` are no longer dropped when translating an OpenAI chat request to Ollama, so multi-turn tool-calling conversations keep their history.
- Multi-turn tool calling to an OpenAI-compatible backend no longer loses the `tool_call_id` linkage between an assistant's `tool_calls` and the following `tool` result messages. `ChatMessage` now captures `tool_call_id` and `name`, the translation carries them (and the assistant call's original `id`/`type`) through the internal Ollama shape, and the outgoing OpenAI request re-emits assistant `tool_calls` with their original ids plus each tool result's `tool_call_id`. A `[user, assistant(tool_calls id=X), tool(result tool_call_id=X)]` history now survives OpenAI to internal to OpenAI with `X` intact, so stricter backends (which reject a tool result whose id matches no prior call) accept replayed tool conversations.
- The OpenAI-compatible backend now forwards tool/function calling in both directions and no longer truncates the final streamed token. Tool definitions are forwarded to the backend (the request struct previously had no `tools` field), and tool calls returned by the backend are surfaced back, parsed from non-streaming responses and reassembled from fragmented streaming deltas (by index) onto a single terminal line. Streamed content that arrives in the same chunk as `finish_reason` is now emitted instead of discarded, and exactly one terminal line is produced per stream (also fixing the duplicate finish/`[DONE]` termination).
- The OpenAI-compatible backend no longer silently drops images from multimodal/vision chat requests. Messages carrying images are now re-emitted as OpenAI multimodal `content` (a text part plus one `image_url` data-URI part per image, with the mime type sniffed from the base64 prefix), so vision requests reach vLLM / llama.cpp / LM Studio instead of being answered on text alone.
- A failed `meshgpu start --connect <invite>` no longer leaves the daemon silently degraded. The initial connection was attempted once and, on failure, swallowed into a single `warn` log line; because the health monitor only re-dials peers that connected at least once, a peer that was down at startup was never retried. The failure is now surfaced as a prominent startup warning (with the target address and likely causes), and a background task retries the peer with exponential backoff (5s up to 5min) until it connects once, after which the health monitor takes over. The mesh-bind error now includes the address, matching the HTTP bind error.
- The release workflow no longer publishes a pre-release tag as the non-prerelease `latest`. `release.yml` triggered on `v*.*.*` (which also matches `v0.2.0-rc1`) and hardcoded `prerelease: false`, so an rc tag became `/releases/latest` and was auto-installed by `meshgpu self-update`. The release is now marked `prerelease` whenever the tag contains a `-`, and GitHub excludes pre-releases from `/releases/latest`, so self-update skips them.
- The rate limiter now uses the snapshot's `written_at` timestamp to guard against clock skew on load. A bucket cannot have been refilled after the snapshot recording it was written, so a `last_refill` timestamp past that point (a backward clock jump or a hand-edited `rate_limiter.json`) is clamped to the write time instead of being treated as freshly refilled, closing a path by which a spent bucket could reset its cap. The field was previously documented as a skew check but never read.
- `BackendError::is_model_not_found` is no longer dead code: the chat, completions, and embeddings handlers now call it instead of open-coding the `Api { status: 404 }` match, so the doc comment ("handlers use this ...") is accurate and the 404-to-mesh-fallback decision has a single source of truth.
- Doc corrections: the `trust.rs` module doc no longer claims rate limiting has no cross-restart persistence (it is snapshotted and restored), and the `[backend] kind` doc now annotates `ollama` (not `openai`) as the section default, matching the actual default.
- An unrecognized `[backend] kind` now fails closed instead of being silently coerced to an Ollama backend. A typo or unsupported name (`kind = "vllm"`) previously fell through the catch-all and routed inference to Ollama's protocol at the Ollama URL with no signal to the operator; `Config::load` now rejects any kind outside `{ollama, openai, auto}` so the daemon exits with a clear error rather than talking the wrong protocol to the wrong endpoint. `build_backend`'s fallback additionally warns rather than silently defaulting.
- Vision chat requests carrying a hosted `http(s)` image URL are no longer silently dropped. Local backends accept images only as inline base64 `data:` URIs, and fetching a remote URL server-side would be an SSRF vector, so `/v1/chat/completions` now rejects such a request with a `400 invalid_request_error` (pointing the caller at base64 data URIs) instead of forwarding the message with the image stripped and answering on text alone. Inline `data:` images are unaffected.
- `/v1/completions` now accepts the array form of `prompt`. The legacy OpenAI API allows `prompt` to be a string or an array of strings; the field was typed as a bare `String`, so any array-form prompt was rejected at the body extractor. A single string or a one-element array is now served; a multi-element (batch) array, which the single-prompt backend cannot serve, is rejected with an explicit `400 invalid_request_error` rather than silently dropping the extra prompts.
- Inference and download requests no longer apply reqwest's *total* request timeout to long-lived transfers. The Ollama and OpenAI backends previously aborted any streamed generation that ran past `timeout_secs` (default 300s), and `meshgpu self-update` aborted the binary download past a 30s total deadline on slow links. Both now use a connect timeout plus a per-read idle timeout, so a stalled transfer still fails but a slow-but-steady one completes; the total deadline is kept only on the quick metadata calls (`list_models`, `embed`).

### Documentation

- README now states the project's scope up front: MeshGPU is a request-level router across your own machines (each whole request goes to the best peer that can serve the model), not a model-sharding system like exo / llama.cpp RPC / Petals. This sets the expectation that the mesh can serve any model that fits on at least one peer but cannot run a model larger than your single biggest machine.
- Docs accuracy sweep against the shipped code: `THREAT_MODEL.md` no longer contradicts itself on invite reuse (invites are replayable-until-expiry, not single-use) and shows the current `mesh3-`/`mesh3r-` invite format instead of legacy `mesh2-`; the README Quick Start uses `mesh3-` codes and the correct 1-hour default expiry, documents the `meshgpu trust` subcommand and `invite create --via-rendezvous`, and notes that `/v1/embeddings` falls back to mesh peers; `ARCHITECTURE.md` now describes the `TrustedClientsVerifier`/TOFU model, the optional API-key auth, the per-peer trust policy and rate limiter, the `embed` relay method, and the full set of files the daemon writes; `CONTRIBUTING.md` now points at the pinned stable toolchain (not nightly), the real clone URL, and drops the `--ignored` test and DCO sign-off instructions that did not match the repo.

### Removed

- Unused internal `find_peer_for_model` and `remove_peers` methods from the mesh networking layer.

---

## [0.1.0]

The initial release, developed across five phases.

### Added

**Phase 1 (Local OpenAI Proxy)**

- OpenAI-compatible HTTP proxy for local Ollama instances.
- `POST /v1/chat/completions` with streaming and non-streaming support.
- `POST /v1/completions` (legacy) with streaming and non-streaming support.
- `GET /v1/models` listing local Ollama models.
- `GET /health` health check.
- `meshgpu init`, `meshgpu start`, `meshgpu proxy`, `meshgpu models`, `meshgpu status` commands.

**Phase 2 (Two-Node Encrypted Mesh)**

- QUIC/mTLS peer-to-peer transport with Ed25519 identity pinning.
- `meshgpu invite create` and `meshgpu invite accept` for pairing nodes.
- Capability exchange: nodes advertise available models on connect.
- Mesh fallback: requests for models not available locally are routed to mesh peers.

**Phase 3 (Persistent Multi-Node Mesh)**

- Persistent peer storage in `~/.meshgpu/peers.json`.
- Auto-reconnect to saved peers on daemon startup.
- `meshgpu peers list` and `meshgpu peers remove` commands.
- `meshgpu start --connect` to connect to a peer on startup.
- Mesh streaming: token-by-token SSE streaming works through peer relay.

**Phase 4 (Smart Routing)**

- Per-peer routing score based on latency, active requests, and failure rate.
- Automatic retry on peer failure with fallback to next-best peer.
- Health monitor that detects dead connections and attempts reconnection every 30 seconds.
- QUIC keep-alive (10-second ping interval, 5-minute idle timeout).

**Phase 5 (Performance and Observability)**

- Prometheus metrics endpoint at `/metrics` with HTTP request counters, latency histograms, and connected peer gauge.
- Embedding support (`POST /v1/embeddings`) backed by Ollama's embed API.
- Function calling / tool use pass-through in chat completions.
- Multimodal image support in chat completions (base64 data URIs).
- CORS configuration in `meshgpu.toml` (`[cors] allowed_origins`).
- Optional API key authentication (`[auth] api_key`).
- Per-peer routing metrics with exponential moving average latency, failure penalty, and active request load.
- Smart routing: requests are scored and sent to the best available peer; failed peers are retried automatically.
