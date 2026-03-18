# MeshGPU API Reference

MeshGPU exposes an OpenAI-compatible REST API. Any client library or tool that works with the OpenAI API can be used with MeshGPU by changing the base URL.

**Base URL:** `http://localhost:8080/v1` (default)

---

## GET /health

Health check endpoint.

**Response:** `200 OK`
```
ok
```

---

## GET /v1/models

List all available models — both local (from Ollama) and remote (from mesh peers).

**Response:** `200 OK`
```json
{
  "object": "list",
  "data": [
    {
      "id": "llama3.2:latest",
      "object": "model",
      "created": 0,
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
- `owned_by: "ollama"` — Model is available on the local Ollama instance.
- `owned_by: "mesh:<node_name>"` — Model is available on a mesh peer.

---

## POST /v1/chat/completions

Create a chat completion. Supports both streaming and non-streaming modes.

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
| `model` | string | Yes | — | Model name (e.g., `llama3.2:latest`) |
| `messages` | array | Yes | — | Conversation messages |
| `messages[].role` | string | Yes | — | `"system"`, `"user"`, or `"assistant"` |
| `messages[].content` | string | Yes | — | Message content |
| `temperature` | float | No | *(model default)* | Sampling temperature (0.0–2.0) |
| `top_p` | float | No | *(model default)* | Nucleus sampling threshold |
| `max_tokens` | int | No | *(model default)* | Maximum tokens to generate |
| `stream` | bool | No | `false` | Enable SSE streaming |
| `stop` | string or array | No | *(none)* | Stop sequences |
| `presence_penalty` | float | No | `0.0` | Penalize tokens already in context |
| `frequency_penalty` | float | No | `0.0` | Penalize frequently used tokens |
| `n` | int | No | `1` | Number of completions (only `1` supported) |
| `user` | string | No | *(none)* | End-user identifier (passed through) |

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

data: {"id":"chatcmpl-abc123","object":"chat.completion.chunk","created":1700000000,"model":"llama3.2:latest","choices":[{"index":0,"delta":{"content":"2"},"finish_reason":null}]}

data: {"id":"chatcmpl-abc123","object":"chat.completion.chunk","created":1700000000,"model":"llama3.2:latest","choices":[{"index":0,"delta":{"content":" +"},"finish_reason":null}]}

data: {"id":"chatcmpl-abc123","object":"chat.completion.chunk","created":1700000000,"model":"llama3.2:latest","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: [DONE]
```

The first chunk contains `delta.role` set to `"assistant"`. Subsequent chunks contain `delta.content` with generated tokens. The final chunk has `finish_reason: "stop"` and is followed by `data: [DONE]`.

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
| `model` | string | Yes | — | Model name |
| `prompt` | string | Yes | — | Text prompt |
| `temperature` | float | No | *(model default)* | Sampling temperature |
| `top_p` | float | No | *(model default)* | Nucleus sampling threshold |
| `max_tokens` | int | No | *(model default)* | Maximum tokens to generate |
| `stream` | bool | No | `false` | Enable SSE streaming |
| `stop` | string or array | No | *(none)* | Stop sequences |
| `presence_penalty` | float | No | `0.0` | Presence penalty |
| `frequency_penalty` | float | No | `0.0` | Frequency penalty |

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

## GET /v1/status

MeshGPU-specific endpoint that returns the current mesh state, peer list, and routing metrics.

### Response

```json
{
  "node_name": "my-machine",
  "mesh_active": true,
  "peer_count": 2,
  "peers": [
    {
      "node_name": "friend-machine",
      "addr": "192.168.1.50:9990",
      "model_count": 2,
      "routing_score": 142,
      "metrics": {
        "successes": 47,
        "failures": 1,
        "active_requests": 0,
        "avg_latency_ms": 142
      }
    },
    {
      "node_name": "gpu-box",
      "addr": "192.168.1.100:9990",
      "model_count": 5,
      "routing_score": 89,
      "metrics": {
        "successes": 120,
        "failures": 0,
        "active_requests": 1,
        "avg_latency_ms": 85
      }
    }
  ],
  "local_models": ["llama3.2:latest"],
  "mesh_models": [
    { "model": "mistral:latest", "peer": "friend-machine" },
    { "model": "codellama:latest", "peer": "friend-machine" },
    { "model": "llama3.2:latest", "peer": "gpu-box" },
    { "model": "deepseek-coder:33b", "peer": "gpu-box" }
  ]
}
```

| Field | Type | Description |
|-------|------|-------------|
| `node_name` | string | This node's hostname |
| `mesh_active` | bool | Whether mesh networking is enabled |
| `peer_count` | int | Number of connected peers |
| `peers` | array | Per-peer details |
| `peers[].routing_score` | int | Current routing score (lower = better) |
| `peers[].metrics.successes` | int | Total successful requests routed to this peer |
| `peers[].metrics.failures` | int | Total failed requests |
| `peers[].metrics.active_requests` | int | Currently in-flight requests |
| `peers[].metrics.avg_latency_ms` | int | Exponential moving average latency |
| `local_models` | array | Models available on local Ollama |
| `mesh_models` | array | Models available on mesh peers |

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
| `400` | `invalid_request` | Malformed request body |
| `404` | `model_not_found` | Model not available locally or on any mesh peer |
| `502` | `upstream_error` | Local Ollama returned an error |
| `502` | `mesh_error` | Mesh relay failed (all peers tried) |
| `500` | `internal_error` | Failed to parse upstream response |

---

## Routing behavior

When a request arrives:

1. **Local first** — The request is sent to the local Ollama instance.
2. **Mesh fallback** — If local fails (model not found, Ollama down), the mesh is queried for peers that have the requested model.
3. **Scored ranking** — Peers are ranked by routing score (lower is better):
   ```
   score = avg_latency_ms + (active_requests * 200) + failure_penalty
   failure_penalty = (failures / total_requests) * 1000
   ```
4. **Retry on failure** — If the best peer fails, the next-best is tried automatically.
5. **Transparent** — The client sees a standard OpenAI response regardless of which node served it.
