# InferMesh API Reference

InferMesh exposes an OpenAI-compatible REST API. Any client library or tool that works with the OpenAI API can be used with InferMesh by changing the base URL.

**Base URL:** `http://localhost:8080` (default)

---

## Request tracing

Every response carries an `X-Request-Id` header. The middleware honors a
caller-provided `X-Request-Id` if it is at most 128 characters of
`[A-Za-z0-9._:-]`; otherwise the proxy generates a `req_<uuid>` value and
echoes that. The id appears on every log line emitted while the request is
in flight, including downstream mesh-relay attempts on the same node, so
correlating a slow or failing request across log files is one grep.

## Authentication

By default no authentication is required. To require a Bearer token, set `api_key` in your `infermesh.toml`:

```toml
[auth]
api_key = "your-secret-key"
```

When configured, all `/v1/*` routes require an `Authorization` header. The scheme name is matched case-insensitively (`Bearer`, `bearer`); the key itself is compared exactly:

```
Authorization: Bearer your-secret-key
```

Requests without a valid token receive `401 Unauthorized`:

```json
{
  "error": {
    "message": "Invalid or missing API key",
    "type": "authentication_error",
    "code": "invalid_api_key"
  }
}
```

### Key scopes

A node shared by several people defines named keys with `[[auth.keys]]`. Every key has a scope that decides what it may do:

| Scope | Routes |
|-------|--------|
| `inference` | `POST /v1/chat/completions`, `POST /v1/completions`, `POST /v1/embeddings`, `GET /v1/models`, `GET /v1/models/{model}`, and a reduced [`GET /v1/status`](#get-v1status) |
| `admin` | Everything above, plus the management routes: `POST /v1/invite`, `POST /v1/peers`, `DELETE /v1/peers/{fingerprint}`, `GET` and `POST /v1/trust`, `POST /v1/models/pull`, the full `GET /v1/status`, and `GET /metrics` |

```toml
[[auth.keys]]
name = "alice"
key = "sk-alice-secret"      # no scope: inference only

[[auth.keys]]
name = "ops"
key = "sk-ops-secret"
scope = "admin"
```

- A `[[auth.keys]]` entry with no `scope` is `inference`. The management routes decide who is in the mesh and what they may use, so a key handed out to run completions does not carry them unless you say so.
- The single `[auth] api_key` is always `admin`. A node with one key behaves as it always has.
- Any other `scope` value is refused at startup, naming the key. It is not guessed at.
- A node with no keys configured has no scopes: every caller can use every route.

A valid key that lacks the scope for a route receives `403`, not `401`, so a client can tell the key is good and the action is what is not permitted:

```json
{
  "error": {
    "message": "This API key is limited to inference. This endpoint needs a key with scope = \"admin\".",
    "type": "permission_error",
    "code": "insufficient_scope"
  }
}
```

The daemon logs each key's name and scope at startup.

`/health` is always unauthenticated. `/metrics` requires an `admin` key whenever an API key is configured, because it discloses key names and per-key volumes; see [GET /metrics](#get-metrics).

---

## GET /health

Health check endpoint. Returns `200 OK` with body `ok` when the server is running. No authentication required.

**Response:** `200 OK`
```
ok
```

---

## GET /metrics

Prometheus metrics endpoint. Exposes HTTP request counters, latency histograms, and connected peer counts.

**Authentication.** This endpoint labels counters with configured API-key names, each key's admitted-request and `429` totals, connected peer names, and routing scores, so it requires a Bearer token with the `admin` [scope](#key-scopes) whenever any key is configured. An `inference` key receives `403`. On a node with no keys the whole API is open and this endpoint is too, unchanged.

Override with `[metrics] require_auth` in `infermesh.toml`: `false` keeps an existing scraper working against an authenticated node on a trusted network. `true` without any configured key is rejected at startup, since with no keys nothing could present one.

An authenticated scrape is attributed to the presenting key and counts against that key's `rate_per_minute`, so give a scraper a key with no quota rather than sharing a rate-limited one.

**Response:** `200 OK` with `Content-Type: text/plain; version=0.0.4; charset=utf-8`

```
# HELP infermesh_http_requests_total Total HTTP requests by path and status code
# TYPE infermesh_http_requests_total counter
infermesh_http_requests_total{path="/v1/chat/completions",status="200"} 42
infermesh_http_requests_total{path="/v1/models",status="200"} 7

# HELP infermesh_http_request_duration_seconds HTTP request duration in seconds
# TYPE infermesh_http_request_duration_seconds histogram
infermesh_http_request_duration_seconds_bucket{path="/v1/chat/completions",le="0.5"} 38
...

# HELP infermesh_http_requests_by_key_total Authenticated HTTP requests by API key name and status code
# TYPE infermesh_http_requests_by_key_total counter
infermesh_http_requests_by_key_total{key="laptop",status="200"} 40

# HELP infermesh_http_tokens_by_key_total Tokens attributed to each API key by kind (prompt or completion)
# TYPE infermesh_http_tokens_by_key_total counter
infermesh_http_tokens_by_key_total{key="laptop",kind="prompt"} 5120
infermesh_http_tokens_by_key_total{key="laptop",kind="completion"} 18344

# HELP infermesh_peers_connected Number of currently connected peers
# TYPE infermesh_peers_connected gauge
infermesh_peers_connected 2

# HELP infermesh_mesh_relay_requests_total Mesh relay requests served by this node, by upstream method and outcome
# TYPE infermesh_mesh_relay_requests_total counter
infermesh_mesh_relay_requests_total{method="chat",outcome="success"} 18

# HELP infermesh_mesh_relay_duration_seconds Time spent forwarding a relay request to local Ollama
# TYPE infermesh_mesh_relay_duration_seconds histogram
infermesh_mesh_relay_duration_seconds_bucket{method="chat",le="1"} 12

# HELP infermesh_mesh_capability_exchange_failures_total Capability-exchange failures after a successful TLS handshake
# TYPE infermesh_mesh_capability_exchange_failures_total counter
infermesh_mesh_capability_exchange_failures_total 0

# HELP infermesh_mesh_reconnect_attempts_total Reconnect attempts to a previously-known peer, by outcome
# TYPE infermesh_mesh_reconnect_attempts_total counter
infermesh_mesh_reconnect_attempts_total{outcome="success"} 4
infermesh_mesh_reconnect_attempts_total{outcome="failure"} 1

# Caller-side view: what happened when this node dialed OUT to a peer to serve
# a model it lacked (the metrics above are the responder side of a relay).

# HELP infermesh_mesh_peer_relay_total Relay requests this node sent to a mesh peer, by peer and outcome
# TYPE infermesh_mesh_peer_relay_total counter
infermesh_mesh_peer_relay_total{peer="node-b",outcome="success"} 15
infermesh_mesh_peer_relay_total{peer="node-b",outcome="failure"} 2
infermesh_mesh_peer_relay_total{peer="node-c",outcome="rate_limited"} 1

# HELP infermesh_mesh_peer_relay_duration_seconds Round-trip duration of a relay request this node sent to a mesh peer
# TYPE infermesh_mesh_peer_relay_duration_seconds histogram
infermesh_mesh_peer_relay_duration_seconds_bucket{peer="node-b",le="1"} 11

# HELP infermesh_mesh_relay_failover_total Relay attempts made against a fallback peer after an earlier peer failed
# TYPE infermesh_mesh_relay_failover_total counter
infermesh_mesh_relay_failover_total 3

# HELP infermesh_mesh_peer_routing_score Current routing score for a mesh peer (lower is better)
# TYPE infermesh_mesh_peer_routing_score gauge
infermesh_mesh_peer_routing_score{peer="node-b"} 120
infermesh_mesh_peer_routing_score{peer="node-c"} 640
```

The `path` label on `infermesh_http_requests_total` and
`infermesh_http_request_duration_seconds` is the route that matched, written as
its template (`/v1/peers/{fingerprint}`, `/v1/models/{*id}`), never the
caller's own URL. A request that matches no route is counted under
`path="unmatched"`. This keeps the number of series fixed no matter what paths
are requested.

Outcome labels on `infermesh_mesh_peer_relay_total` are `success`, `failure`,
`denied` (peer trust policy rejected the request), and `rate_limited` (peer
quota exhausted). A peer that times out is counted as `failure`.

`infermesh_peers_connected` counts the peers listed in `/v1/status`, which
includes a peer whose connection has just closed until this node has tried to
reconnect to it.

`infermesh_mesh_peer_routing_score` is read from the live peer table when
`/metrics` is scraped, so it reflects each peer's standing at that moment and
a peer that has disconnected drops out rather than leaving a stale score
behind. It is deliberately not sampled per request: a score includes the
peer's in-flight penalty, so recording it at routing time froze one decision's
transient value into the gauge and could rank a healthy peer worse than a
failing one. The gauge is the measured part of the score only: latency, load
and failures. The penalties for a model that is not loaded or not on an
accelerator depend on the model being asked for and are added when a request
is ranked, and a peer that has not served a request yet reads 0 here.

---

## GET /v1/models

List all available models - both local (from Ollama) and remote (from mesh peers). Requires authentication if an API key is configured.

**Response:** `200 OK`
```json
{
  "object": "list",
  "data": [
    {
      "id": "llama3.2:latest",
      "object": "model",
      "created": 1705322096,
      "owned_by": "ollama"
    },
    {
      "id": "mistral:latest",
      "object": "model",
      "created": 0,
      "owned_by": "mesh:friend-machine"
    }
  ]
}
```

**Fields:**
- `owned_by: "ollama"` - Model is available on the local Ollama instance.
- `owned_by: "mesh:<node_name>"` - Model is served by a directly connected mesh peer.
- `owned_by: "via:<node_name>"` - Model is not served by any directly connected peer, but that peer can reach a node that serves it and will forward the request.

Each entry also carries an `infermesh` object. Its `providers` list names every place a request for the model can go, using the same three forms: `"local"`, `"mesh:<node_name>"`, `"via:<node_name>"`. A model appears as `via:` only when nothing closer offers it: one this node serves, or that a direct peer serves, is not additionally listed as reachable. The object carries `parameter_size`, `quantization`, `family`, `context_length` and `capabilities` where known; a `via:` model has none of these, because a peer advertises only the names of what it can reach.

An API key with the `inference` [scope](#key-scopes) sees `mesh` in place of `mesh:<node_name>` and `via:<node_name>`, in both `owned_by` and `providers`.

**Error:** `503 Service Unavailable` if Ollama is unreachable and no mesh models are available.

---

## GET /v1/models/{model}

Retrieve one model: the same object that model has in the `GET /v1/models` listing, including its `infermesh` extension. The id is used as given and may contain colons and slashes (`llama3.2:latest`, `hf.co/org/name:q4`).

`404` with `"type": "model_not_found"` if the model is neither local nor on the mesh. Requires authentication if an API key is configured; an `inference` key is sufficient.

---

## Request validation

These are checked before the request reaches a backend, so an invalid request
never costs an inference. All return `400` with
`"type": "invalid_request_error"`.

| Condition | Applies to |
|---|---|
| `model` missing, empty, or whitespace only | chat, completions, embeddings |
| `messages` empty, or carrying no text, images, or tool calls | chat |
| `prompt` empty or whitespace only | completions |
| `prompt` given as an array with no entries or more than one (batches are not supported; `code: "unsupported_parameter"`) | completions |
| `temperature` outside 0 to 2, or `top_p` outside 0 to 1 | chat, completions |
| `presence_penalty` or `frequency_penalty` outside -2 to 2 | chat, completions |
| `max_tokens` of 0 (on chat, `max_completion_tokens` is accepted as another name for the same limit) | chat, completions |
| `input` that is `null`, an empty string, an empty array, or an array containing an empty or null entry | embeddings |
| `n` greater than 1 | chat, completions |
| A hosted `http(s)` image URL rather than an inline `data:` URI | chat |

Two things are deliberately *not* validated:

- **`role` is passed through, not checked against a list.** The set of valid
  roles has grown over time and backends accept custom ones, so an allowlist
  here would refuse requests the backend would have served.
- **`content: null` is accepted.** An assistant message carrying only
  `tool_calls` has null content by design, so refusing it would break tool
  calling. The "no content" check above looks at the conversation as a whole
  rather than at any single message.

---

## Mesh relay errors

When a request is served by a mesh peer rather than locally, a failure on the
peer's side is reported with the cause rather than as a generic read error.
The peer resets the relay stream with a code that the caller decodes:

| Cause | Status | Message shape |
|---|---|---|
| Peer's trust policy refused the request | `403` | `Peer '<node>' denied this request (trust policy)` |
| Peer's per-peer quota exhausted | `429` | `Peer '<node>' rate-limited this request` |
| Peer reachable but its own backend failed | `502` | `Peer '<node>' could not serve this request: its backend failed` |
| Peer rejected the request as malformed | `502` | `Peer '<node>' rejected this request as malformed or unsupported` |

The `403` carries `"type": "permission_denied"` and the `429` carries
`"type": "rate_limit_exceeded"`, with no `Retry-After` header: the quota is the
peer's, and this node does not know when it refills. Both `502`s are
`"type": "mesh_error"`.

A peer running a build that predates these codes closes the stream without
one, which still falls back to a generic `502` naming the peer.

The table holds whether or not the request set `"stream": true`. A refusal
arrives before any output, so a streaming request receives it as an ordinary
JSON error response with the status above, not as a server-sent event. Only a
failure after output has started is reported in-band, as an `event: error`
frame on the stream.

These codes survive a forward. If the peer you are connected to does not have
the model but can reach a node that does, it forwards the request and passes
the far node's refusal back with its reason intact, so a trust denial two hops
away still arrives as `403` rather than as a generic relay failure. The node
named in the message is the peer this node talked to, which is the only hop it
can attest to; the refusal may have originated further along that path.

---

## POST /v1/chat/completions

Create a chat completion. Supports both streaming and non-streaming modes. Requests route to the local Ollama instance first; if the model is not found locally, the request falls back to mesh peers.

### Request

```json
{
  "model": "llama3.2:latest",
  "messages": [
    { "role": "system", "content": "You are a helpful assistant." },
    { "role": "user", "content": "What is 2+2?" }
  ],
  "temperature": 0.7,
  "top_p": 0.9,
  "max_tokens": 256,
  "stream": false,
  "stop": ["\n"],
  "presence_penalty": 0.0,
  "frequency_penalty": 0.0
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `model` | string | Yes | - | Model name (e.g., `llama3.2:latest`) |
| `messages` | array | Yes | - | Conversation messages |
| `messages[].role` | string | Yes | - | `"system"`, `"user"`, `"assistant"`, or `"tool"`. Passed through to the backend without being checked against a list |
| `messages[].content` | string, array, or null | No | - | Message content. An array of content parts may carry images as inline `data:` URIs. May be null or absent on an assistant message that carries only `tool_calls` |
| `temperature` | float | No | *(model default)* | Sampling temperature. Must be between 0 and 2; outside that returns `400`. |
| `top_p` | float | No | *(model default)* | Nucleus sampling threshold. Must be between 0 and 1; outside that returns `400`. |
| `max_tokens` | int | No | *(model default)* | Maximum tokens to generate |
| `stream` | bool | No | `false` | Enable SSE streaming |
| `stop` | string or array | No | *(none)* | Stop sequences |
| `presence_penalty` | float | No | *(backend default)* | Penalize tokens already in context. On an Ollama backend the two penalties become one `repeat_penalty` of `1 + max(presence, frequency)`, and a value of 0 or less has no effect |
| `frequency_penalty` | float | No | *(backend default)* | Penalize frequently used tokens. See `presence_penalty` |
| `n` | int | No | `1` | Number of completions. Values greater than `1` return `400 invalid_request_error` (only `1` is implemented). |
| `user` | string | No | *(none)* | End-user identifier. Accepted for client compatibility and not forwarded to the backend or to a peer |
| `tools` | array | No | *(none)* | Tool/function definitions |
| `tool_choice` | string or object | No | *(none)* | Tool choice mode. Forwarded to OpenAI-compatible backends; the native Ollama backend has no equivalent and ignores it. |
| `stream_options.include_usage` | bool | No | `false` | When `true` on a streaming request, emits a final SSE chunk with `choices: []` and a populated `usage` object before `[DONE]`. |

### Tool calls

When the model invokes a tool, the assistant message includes `tool_calls`
instead of (or alongside) `content`. The finish reason is `"tool_calls"`.

```json
{
  "id": "chatcmpl-abc123",
  "object": "chat.completion",
  "created": 1700000000,
  "model": "llama3.2:latest",
  "choices": [
    {
      "index": 0,
      "message": {
        "role": "assistant",
        "tool_calls": [
          {
            "id": "call_abc",
            "type": "function",
            "function": {
              "name": "get_weather",
              "arguments": "{\"location\":\"Paris\"}"
            }
          }
        ]
      },
      "finish_reason": "tool_calls"
    }
  ],
  "usage": {"prompt_tokens": 40, "completion_tokens": 12, "total_tokens": 52}
}
```

In streaming mode, the chunk that carries `tool_calls` arrives in
`choices[0].delta.tool_calls`. Ollama emits the calls as a single message,
so InferMesh forwards them in one chunk rather than splitting them across
multiple deltas.

### Non-streaming response

```json
{
  "id": "chatcmpl-abc123",
  "object": "chat.completion",
  "created": 1700000000,
  "model": "llama3.2:latest",
  "choices": [
    {
      "index": 0,
      "message": {
        "role": "assistant",
        "content": "2 + 2 = 4."
      },
      "finish_reason": "stop"
    }
  ],
  "usage": {
    "prompt_tokens": 25,
    "completion_tokens": 8,
    "total_tokens": 33
  }
}
```

### Streaming response

When `stream: true`, the response is sent as Server-Sent Events (SSE):

```
data: {"id":"chatcmpl-abc123","object":"chat.completion.chunk","created":1700000000,"model":"llama3.2:latest","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}

data: {"id":"chatcmpl-abc123","object":"chat.completion.chunk","created":1700000000,"model":"llama3.2:latest","choices":[{"index":0,"delta":{"content":"2 + 2 = 4."},"finish_reason":null}]}

data: {"id":"chatcmpl-abc123","object":"chat.completion.chunk","created":1700000000,"model":"llama3.2:latest","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: [DONE]
```

The first chunk contains `delta.role` set to `"assistant"`. Subsequent chunks contain `delta.content` with generated tokens. The final chunk has `finish_reason: "stop"` and is followed by `data: [DONE]`.

A stream that could not be completed ends with an `event: error` frame instead, and no `data: [DONE]`:

```
event: error
data: {"error":{"message":"The server shut down before this response finished","type":"server_shutdown"}}
```

| `type` | When |
|--------|------|
| `stream_error` | The local backend or the peer serving the request failed or was lost after output had started, with no more specific cause |
| `permission_denied`, `rate_limit_exceeded`, `mesh_error` | The serving peer reset the stream after output had started, with one of the causes under [Mesh relay errors](#mesh-relay-errors) |
| `server_shutdown` | This node was stopped and the reply was still running when its shutdown drain ran out |

Treat a stream that ends without `data: [DONE]` as incomplete, whether or not an error frame precedes the end. The same applies to `/v1/completions`.

**Shutdown.** A node that is told to stop finishes the replies it is already streaming before it exits, for up to `[timeouts] shutdown_drain_secs` (30 by default). It accepts no new connections during that time, so a new request gets a connection error and should be retried against another node or after the restart.

---

## POST /v1/completions

Create a text completion (legacy endpoint). Supports streaming and non-streaming.

### Request

```json
{
  "model": "llama3.2:latest",
  "prompt": "The capital of France is",
  "temperature": 0.7,
  "max_tokens": 50,
  "stream": false
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `model` | string | Yes | - | Model name |
| `prompt` | string or one-element array | Yes | - | Text prompt. An array with no entries or several is refused with `400` |
| `temperature` | float | No | *(model default)* | Sampling temperature. Must be between 0 and 2; outside that returns `400`. |
| `top_p` | float | No | *(model default)* | Nucleus sampling threshold. Must be between 0 and 1; outside that returns `400`. |
| `max_tokens` | int | No | *(model default)* | Maximum tokens to generate |
| `stream` | bool | No | `false` | Enable SSE streaming |
| `stop` | string or array | No | *(none)* | Stop sequences |
| `presence_penalty` | float | No | *(backend default)* | Presence penalty. Handled as on [chat completions](#post-v1chatcompletions) |
| `frequency_penalty` | float | No | *(backend default)* | Frequency penalty |
| `n` | int | No | `1` | Values greater than `1` return `400` |
| `stream_options.include_usage` | bool | No | `false` | When `true` on a streaming request, emits a final chunk with `choices: []` and a populated `usage` object before `[DONE]` |

### Non-streaming response

```json
{
  "id": "cmpl-abc123",
  "object": "text_completion",
  "created": 1700000000,
  "model": "llama3.2:latest",
  "choices": [
    {
      "index": 0,
      "text": " Paris.",
      "finish_reason": "stop"
    }
  ],
  "usage": {
    "prompt_tokens": 7,
    "completion_tokens": 3,
    "total_tokens": 10
  }
}
```

### Streaming response

```
data: {"id":"cmpl-abc123","object":"text_completion","created":1700000000,"model":"llama3.2:latest","choices":[{"index":0,"text":" Paris","finish_reason":null}]}

data: {"id":"cmpl-abc123","object":"text_completion","created":1700000000,"model":"llama3.2:latest","choices":[{"index":0,"text":".","finish_reason":null}]}

data: {"id":"cmpl-abc123","object":"text_completion","created":1700000000,"model":"llama3.2:latest","choices":[{"index":0,"text":"","finish_reason":"stop"}]}

data: [DONE]
```

---

## POST /v1/embeddings

Generate embeddings for one or more inputs. Requests route to the local Ollama instance first; if the model is not found locally (404) or the local Ollama is unreachable (502), the proxy falls back to mesh peers that have the embedding model.

### Request

```json
{
  "model": "nomic-embed-text:latest",
  "input": "The quick brown fox"
}
```

`input` may be a single string or an array of strings:

```json
{
  "model": "nomic-embed-text:latest",
  "input": ["sentence one", "sentence two"]
}
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `model` | string | Yes | Embedding model name |
| `input` | string or array | Yes | Text(s) to embed |

### Response

```json
{
  "object": "list",
  "model": "nomic-embed-text:latest",
  "data": [
    {
      "object": "embedding",
      "index": 0,
      "embedding": [0.0023, -0.0047, 0.0156, ...]
    }
  ],
  "usage": {
    "prompt_tokens": 6,
    "total_tokens": 6
  }
}
```

---

## POST /v1/models/pull

Ask a node in the mesh to provision (download or warm) a model and stream its pull progress back. The proxy relays the request over the mesh to the target node, which runs the pull on its own backend (Ollama `POST /api/pull`). Backends that cannot provision models (OpenAI-compatible servers) return an error. Requires a key with the `admin` [scope](#key-scopes) when authentication is configured.

The target may be a connected peer or a node one hop past a connected peer. For the second kind the peer in between forwards the request and the progress, under the same hop limit and loop guard as forwarded inference.

The target acts on a pull only if its trust policy holds a grant for this node's key that sets `allow_pull` and whose `models` cover the model (see [`/v1/trust`](#get--post-v1trust)). `default_allow = true` is not enough: it permits inference and never a pull. This applies to a connected peer and to a node further out alike. A node in between applies its ordinary trust policy to the request before carrying it. Each node also limits pulls to 10 per minute per originating node.

### Request

```json
{
  "model": "qwen2.5-coder",
  "peer": "workshop-box"
}
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `model` | string | Yes | Model to provision on the peer |
| `peer` | string | One of `peer`/`anywhere` | The node to pull on: its node name, its fingerprint, or its 64-hex public key. A connected peer is preferred over a node further out with the same name |
| `anywhere` | bool | One of `peer`/`anywhere` | Pull on any one connected peer instead of a named one. Never reaches past a connected peer |

### Response

`200 OK` with `Content-Type: application/x-ndjson`, streaming the peer's pull progress verbatim, one JSON object per line:

```
{"status":"pulling manifest"}
{"status":"downloading sha256:...","total":4920750592,"completed":1203982336}
{"status":"success"}
```

Once the `200` stream has started a later failure cannot change the status: the
body simply ends. Treat a stream that ends without `{"status":"success"}` as
failed. If both `peer` and `anywhere` are sent, `peer` is used.

Errors:

| Status | `code` | Meaning |
|--------|--------|---------|
| `400` | | Empty model (`code: "missing_required_parameter"`), no target, or mesh disabled |
| `400` | `ambiguous_peer` | `peer` matches more than one node. The message lists them with their fingerprints; name the one you mean by fingerprint |
| `403` | `pull_not_permitted` | The target has no grant for this node with `allow_pull` covering the model |
| `403` | | The target, or the node in between, refused the request under its ordinary trust policy |
| `404` | | No reachable node matches `peer` (the message lists the nodes that can be reached and through which peer), or there are no connected peers |
| `429` | | The target or the node in between rate-limited the request |
| `502` | `target_unreachable` | The node in between is no longer connected to the target, or the hop limit does not allow the forward |
| `502` | | A node was unreachable, its backend failed, or it closed the stream |

CLI: `infermesh models pull <model> --peer <node>` or `--anywhere` drives this endpoint and renders the progress.

---

## POST /v1/peers

Connect a running daemon to a new peer at runtime, without a restart. The daemon decodes the invite, dials and mTLS-verifies the peer, and persists it to `peers.json` (so it is reconnected on the next restart), exactly as `infermesh start --connect <invite>` does at startup. The peer is admitted through the node's existing trust model. Requires a key with the `admin` [scope](#key-scopes) when authentication is configured.

### Request

```json
{
  "invite": "mesh3-..."
}
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `invite` | string | Yes | Invite code from the peer (`infermesh invite create`) |

### Response

`200 OK`:

```json
{
  "connected": true,
  "fingerprint": "aapCSs3sYU7",
  "addr": "192.168.1.42:9990"
}
```

Errors: `400` (mesh disabled or malformed invite), `502` (peer unreachable / dial failed). The `fingerprint` is the handle for `infermesh peers remove`.

CLI: `infermesh peers add <invite>` drives this endpoint.

---

## DELETE /v1/peers/{fingerprint}

Forget a peer at runtime: close its connection and drop it from `peers.json` so it is not reconnected on restart. The `fingerprint` is the value shown per peer in `/v1/status` (first 8 bytes of the public key, base58, 11 characters). Requires a key with the `admin` [scope](#key-scopes) when authentication is configured.

### Response

`200 OK` `{ "removed": true, "fingerprint": "aapCSs3sYU7" }`. Errors: `400` (mesh disabled), `404` (no active or saved peer with that fingerprint).

---

## POST /v1/invite

Mint a fresh invite code for this node so an operator can hand it to a peer (the console equivalent of `infermesh invite create`). Both fields are optional; `POST` with `{}` for a one-hour invite advertising this node's mesh endpoint. Requires a key with the `admin` [scope](#key-scopes) when authentication is configured.

### Request

```json
{
  "addr": "192.168.1.42:9990",
  "expires_hours": 24
}
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `addr` | string | No | Advertised address peers should dial, as `ip:port`. Defaults to loopback on this node's mesh port, because the listener binds a wildcard address and the node cannot tell which of its addresses a peer can reach. Pass this node's network address for a peer on another machine |
| `expires_hours` | int | No | Hours until the invite expires (default 1). Must be at least 1 and at most 876000; anything else is `400` |

### Response

`200 OK` `{ "invite": "mesh3-...", "addr": "192.168.1.42:9990", "expires_at": 1765400000, "local_only": false }`. A peer redeems the code with `infermesh peers add` (or `POST /v1/peers`).

`local_only` is `true` when `addr` is a loopback address, which is what the default produces. Such an invite only works for a node on the same machine; show that to the user before the code is sent anywhere else.

Errors: `400` when the mesh is disabled, when `addr` is not `ip:port`, or when `expires_hours` is out of range.

---

## GET / POST /v1/trust

View and edit the node's per-peer authorization policy, the same policy the relay enforces on inbound relay requests. Edits are persisted to `trust.toml` and take effect on the next relay without a restart. Edits made outside this endpoint, with `infermesh trust` or by editing `trust.toml` directly, are picked up by a running node within a few seconds. Both methods require a key with the `admin` [scope](#key-scopes) when authentication is configured.

**`GET`** returns the current policy, plus who each granted key belongs to:

```json
{
  "default_allow": false,
  "grants": [
    { "peer": "d6994ddb...c98530", "models": ["llama*"], "rate_per_minute": 60,
      "expires_at": null, "note": "Bob's laptop", "allow_pull": true }
  ],
  "peers": [
    { "peer": "d6994ddb...c98530", "fingerprint": "ctsuGZShfHz", "node_name": "workstation" }
  ]
}
```

`allow_pull` appears on a grant only when it is set. `rate_per_minute`, `expires_at` (Unix seconds) and `note` are always present and `null` when unset. A revoked peer shows as a grant with `"models": []` and `"note": "revoked"`. A grant stores the peer's 64-hex public key. `peers` gives the same key's `fingerprint`, the short handle `/v1/status` and `infermesh peers list` use, and its `node_name` when that peer is connected right now. Join the two on `peer`.

**`POST`** applies one edit (tagged by `action`) and returns the updated policy in the same shape as `GET`:

```json
{ "action": "set_default", "allow": false }
{ "action": "revoke", "peer": "<64-hex public key>" }
{ "action": "remove", "peer": "<64-hex public key>" }
{ "action": "add", "peer": "<64-hex>", "models": ["llama*"], "rate": 60, "expires_hours": 24, "note": "Bob's laptop", "allow_pull": false }
```

| Action | Fields | Effect |
|--------|--------|--------|
| `set_default` | `allow` (bool) | Allow or deny peers with no explicit grant |
| `revoke` | `peer` | Replace a peer's entry with deny-all. The entry stays and overrides the default |
| `remove` | `peer` | Delete a peer's entry, so the peer is judged by the default again |
| `add` | `peer`, `models`, optional `rate`/`expires_hours`/`note`/`allow_pull` | Grant a peer access to model globs. `allow_pull: true` also lets the peer make this node download those models ([`POST /v1/models/pull`](#post-v1modelspull)); it defaults to `false` and replaces whatever the peer's previous entry said |

`peer` must be the 64-hex public key here; the fingerprint and node-name shorthand is a convenience of the `infermesh trust` command, which resolves it against the peers this node has saved.

Errors: `400` (mesh disabled, malformed peer key, empty `models` on `add`, or an `expires_hours` too large to represent), `404` (`remove` for a peer that has no entry), `500` (the policy could not be written to `trust.toml`). These mirror the `infermesh trust` subcommands.

---

## GET /v1/status

InferMesh-specific endpoint that returns the current mesh state, peer list, and routing metrics. Requires authentication if an API key is configured.

What it returns depends on the [scope](#key-scopes) of the key presented. The response below is the full view, served to an `admin` key and to any caller on a node with no keys. Its `scope` field is `"admin"`.

An `inference` key is served a reduced view, with exactly these fields:

```json
{
  "node_name": "my-machine",
  "scope": "inference",
  "mesh_active": true,
  "local_models": ["llama3.2:latest"],
  "mesh_models": [{ "model": "mistral:latest" }]
}
```

That is enough to pick a model and see whether the mesh is up. It leaves out `peers`, `peer_count`, `recent_routes`, `total_mesh_requests` and `auth_keys`, and a mesh model is named without the peer that serves it (likewise on `GET /v1/models`, where its `infermesh.providers` entry and `owned_by` read `mesh` in place of `mesh:<node>`): who else is in the mesh, where they are, and how much each key is used are not an inference caller's to know. Read `scope` to decide what to offer rather than probing a management route for a `403`.

### Response

```json
{
  "node_name": "my-machine",
  "scope": "admin",
  "mesh_active": true,
  "peer_count": 2,
  "total_mesh_requests": 167,
  "peers": [
    {
      "node_name": "friend-machine",
      "addr": "192.168.1.50:9990",
      "fingerprint": "aapCSs3sYU7",
      "model_count": 2,
      "routing_score": 142,
      "metrics": {
        "successes": 47,
        "failures": 1,
        "active_requests": 0,
        "avg_latency_ms": 142,
        "consecutive_failures": 0
      },
      "accelerator": true,
      "loaded_models": ["mistral:latest"],
      "connected": true,
      "accepting_requests": true,
      "neighbors": [
        { "node_name": "spoke", "fingerprint": "ctsuGZShfHz", "public_key": "d6994ddb...c98530" }
      ]
    },
    {
      "node_name": "gpu-box",
      "addr": "192.168.1.100:9990",
      "fingerprint": "7HkQm2VxPdR",
      "model_count": 5,
      "routing_score": 285,
      "metrics": {
        "successes": 120,
        "failures": 0,
        "active_requests": 1,
        "avg_latency_ms": 85,
        "consecutive_failures": 0
      },
      "accelerator": true,
      "loaded_models": ["llama3.2:latest"],
      "connected": true,
      "accepting_requests": true
    }
  ],
  "local_models": ["llama3.2:latest"],
  "mesh_models": [
    { "model": "mistral:latest", "peer": "friend-machine" },
    { "model": "codellama:latest", "peer": "friend-machine" },
    { "model": "llama3.2:latest", "peer": "gpu-box" },
    { "model": "deepseek-coder:33b", "peer": "gpu-box" }
  ],
  "recent_routes": [
    { "model": "mistral:latest", "peer": "friend-machine", "score": 142, "ok": true, "unix_secs": 1795922181 }
  ],
  "auth_keys": [
    { "name": "alice", "scope": "inference", "rate_per_minute": 60, "requests": 31, "prompt_tokens": 4210, "completion_tokens": 9833 }
  ]
}
```

| Field | Type | Description |
|-------|------|-------------|
| `node_name` | string | This node's name: the one saved by `infermesh init --name`, otherwise a two-word name derived from its public key |
| `scope` | string | `"admin"` for this full view, `"inference"` for the reduced one |
| `mesh_active` | bool | Whether mesh networking is enabled |
| `peer_count` | int | Number of entries in `peers`. That includes a peer shown with `connected: false`, until this node has tried to reconnect to it |
| `total_mesh_requests` | int | Requests this node has routed to a peer since the daemon started, successful or not. Counts attempts, so a request that failed over to a second peer counts twice. Does not fall when a peer disconnects |
| `peers` | array | Per-peer details |
| `peers[].addr` | string | Address of the peer's mesh endpoint |
| `peers[].fingerprint` | string | Short handle for the peer (first 8 bytes of its public key, base58). The value `DELETE /v1/peers/{fingerprint}` and `infermesh peers remove` take |
| `peers[].model_count` | int | Models the peer serves itself and offers to this node |
| `peers[].accelerator` | bool or null | Whether the peer reports a model loaded on an accelerator. `null` when it cannot say: a backend with no such notion, or nothing currently loaded. `null` does not mean no GPU |
| `peers[].loaded_models` | array | Models the peer currently holds in memory. Empty when it reports none |
| `peers[].connected` | bool | `false` once the connection to the peer has closed. The peer stays listed until this node has tried to reconnect, but nothing is routed to it and its models are not offered |
| `peers[].accepting_requests` | bool | `false` while the peer is shutting down, or when its trust policy allows this node nothing. Not routed to in either case |
| `peers[].neighbors` | array | Nodes the peer says it is connected to, leaving out this node and nodes this node is connected to itself. Each has `node_name`, `fingerprint` and `public_key` (64 hex). These are the nodes a pull can reach one hop out. The list is the peer's claim and is not verified. Not part of the inference-scope view |
| `peers[].routing_score` | int | The measured part of the routing score (lower = better): latency, load and failures. It leaves out the per-model penalties for a model that is not loaded or not on an accelerator, and is 0 for a peer that has not served a request yet, which is ranked at the median when a request is routed |
| `peers[].metrics.successes` | int | Successful requests routed to this peer over the current connection. The `metrics` block starts from zero each time the peer connects, so that a routing score does not carry failures from before a restart; a peer showing no traffic may still have been used earlier |
| `peers[].metrics.failures` | int | Failed requests over the current connection |
| `peers[].metrics.active_requests` | int | Currently in-flight requests |
| `peers[].metrics.avg_latency_ms` | int | Exponential moving average latency |
| `peers[].metrics.consecutive_failures` | int | Failures since the last success. Returns to zero on the next success |
| `local_models` | array | Models available on the local backend |
| `mesh_models` | array | Models this node can route to through the mesh |
| `recent_routes` | array | The most recent mesh routing decisions (up to 50), newest first: `model`, the `peer` chosen, its measured `score` at that moment (computed with the node's `[mesh.routing]` weights, without the per-model cold and CPU-only penalties), whether the attempt succeeded (`ok`), and `unix_secs` |
| `auth_keys` | array | Per-key usage since the daemon started: `name`, `scope`, `rate_per_minute` (null when the key has no quota), `requests`, `prompt_tokens`, `completion_tokens`. Present only when keys are configured. Key values are never included |

`mesh_models` covers both models a connected peer serves itself and models
that peer can reach by forwarding one hop further. In the indirect case,
`peer` names the peer this node would send the request to, not the node that
ultimately serves it. A model reachable through more than one peer appears
once, attributed to one of them. A peer that serves it directly is preferred
over one that forwards; among equals the choice is arbitrary and is not the
routing order.

---

## Error responses

All error responses follow the OpenAI error format:

```json
{
  "error": {
    "message": "Model 'gpt-4' not available locally or on mesh",
    "type": "model_not_found",
    "code": null
  }
}
```

| HTTP Status | Type | When |
|-------------|------|------|
| `400` | `invalid_request_error` | Malformed or missing request body, or a value that fails [request validation](#request-validation) |
| `413` | `invalid_request_error` | Request body larger than 32 MiB (`code: "request_too_large"`) |
| `401` | `authentication_error` | Missing or invalid API key |
| `403` | `permission_error` | Valid key without the `admin` scope on a management route (`code: "insufficient_scope"`) |
| `403` | `permission_denied` | A mesh peer's trust policy refused the request, or refused a pull (`code: "pull_not_permitted"`). See [Mesh relay errors](#mesh-relay-errors) |
| `404` | `invalid_request_error` | No such route (`code: "unknown_route"`). The message names the method and path. `/v1/responses` is not supported and the message says to use `/v1/chat/completions` |
| `429` | `rate_limit_error` | The API key's `rate_per_minute` is exhausted. Carries a `Retry-After` header with the whole seconds until the next request will be admitted |
| `429` | `rate_limit_exceeded` | A mesh peer's quota for this node is exhausted. No `Retry-After` header |
| `404` | `model_not_found` | The local backend reported the model missing and no mesh peer serves or can reach it. Also `GET /v1/models/{model}` for a model that is not listed |
| `404` | `upstream_error` | The mesh is disabled and the local backend reported the model missing |
| `404` | `not_found` | `DELETE /v1/peers/{fingerprint}` for an unknown peer, or a pull whose target cannot be found |
| `502` | `upstream_error` | The local backend failed or could not be reached. If the mesh was tried and no peer serves the model, the message ends with "no mesh peer serves this model either"; this is returned in place of `model_not_found` because the model may well exist locally |
| `502` | `mesh_error` | Mesh relay failed (all peers tried), a peer's non-streaming response exceeded 10 MiB, or `POST /v1/peers` could not reach the peer |
| `503` | `service_unavailable` | `GET /v1/models` only: the local backend is unreachable and no mesh models are available |
| `500` | `internal_error` | Failed to parse upstream response |

---

## Routing behavior

When a request arrives:

1. **Local first** - The request is sent to the local backend.
2. **Mesh fallback** - If local fails (model not found, backend down), the mesh is queried for peers that have the requested model.
3. **Scored ranking** - Peers are ranked by routing score (lower is better):
   ```
   score = avg_latency_ms
         + (active_requests * 200)
         + (failures / total_requests) * 1000
         + (consecutive_failures * 500)
         + 5000 if the peer reports the model is not currently loaded
         + 2000 if the peer has models loaded and none is on an accelerator
   ```
   The weights are the defaults of `[mesh.routing]` in `infermesh.toml`. A
   peer that has not completed a request yet is ranked at the median of the
   peers that have, rather than at zero. A peer that serves the model itself
   is always tried before a peer that would forward the request one hop
   further; the two load penalties apply only to peers that serve the model
   themselves. A chat request that carries an image prefers peers whose copy
   of the model advertises the `vision` capability, and falls back to matching
   by name when none does.
4. **Retry on failure** - If the best peer fails, the next-best is tried automatically.
5. **Transparent** - The client sees a standard OpenAI response regardless of which node served it.

Embeddings follow the same path: local first, then mesh peers that have the embedding model.
