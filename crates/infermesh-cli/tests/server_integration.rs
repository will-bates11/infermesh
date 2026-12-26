use axum::Router;
use axum::routing::{get, post};
use infermesh::auth::AuthState;
use infermesh::proxy::{AppState, RouterConfig, create_router_with_config};
use infermesh_core::backend_ollama::OllamaBackend;
use infermesh_core::config::{ApiKeyConfig, AuthConfig, MetricsConfig};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;

fn init_crypto() {
    let _ = infermesh_net::transport::crypto_provider().install_default();
}

fn no_mesh_state(ollama_url: &str) -> AppState {
    AppState {
        backend: Arc::new(OllamaBackend::new(ollama_url).unwrap()),
        mesh: None,
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "test-node".to_string(),
    }
}

/// Bind `state`'s router on an ephemeral port and return its address.
async fn serve(state: AppState) -> SocketAddr {
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

#[tokio::test]
async fn test_health_endpoint_returns_200_ok() {
    init_crypto();
    let state = no_mesh_state("http://localhost:11434");
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let resp = reqwest::get(format!("http://{addr}/health")).await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "ok");
}

#[tokio::test]
async fn test_chat_completions_ollama_unreachable_returns_openai_error_schema() {
    init_crypto();
    let state = no_mesh_state("http://127.0.0.1:1");
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "llama3:8b",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();

    assert!(!resp.status().is_success());
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(
        body.get("error").is_some(),
        "response must have 'error' key"
    );
    let error = &body["error"];
    assert!(error.get("message").is_some(), "error must have 'message'");
    assert!(error.get("type").is_some(), "error must have 'type'");
}

#[tokio::test]
async fn test_completions_ollama_unreachable_returns_openai_error_schema() {
    init_crypto();
    let state = no_mesh_state("http://127.0.0.1:1");
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/v1/completions"))
        .json(&serde_json::json!({
            "model": "codellama",
            "prompt": "fn main"
        }))
        .send()
        .await
        .unwrap();

    assert!(!resp.status().is_success());
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(
        body.get("error").is_some(),
        "response must have 'error' key"
    );
    let error = &body["error"];
    assert!(error.get("message").is_some());
    assert!(error.get("type").is_some());
}

#[tokio::test]
async fn test_models_aggregates_from_mock_ollama() {
    init_crypto();

    // Spin up a mock Ollama server
    let mock_app = Router::new().route(
        "/api/tags",
        get(|| async {
            axum::Json(serde_json::json!({
                "models": [{"name": "llama3:8b"}]
            }))
        }),
    );
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr: SocketAddr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(mock_listener, mock_app).await.unwrap();
    });

    let state = no_mesh_state(&format!("http://{mock_addr}"));
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let resp = reqwest::get(format!("http://{addr}/v1/models"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let data = body["data"].as_array().unwrap();
    assert_eq!(data.len(), 1);
    assert_eq!(data[0]["id"], "llama3:8b");
}

/// Spin up a mock Ollama server that:
///   - lists `models` on /api/tags
///   - returns 404 for any /api/chat call whose request model is not in `models`
///   - otherwise returns a fixed completion containing `reply`
async fn mock_ollama(models: Vec<&'static str>, reply: &'static str) -> SocketAddr {
    let allowed: Arc<Vec<&'static str>> = Arc::new(models.clone());
    let allowed_for_chat = Arc::clone(&allowed);
    let allowed_for_show = Arc::clone(&allowed);

    let app = Router::new()
        .route(
            // /api/show reports model_info with an arch-prefixed context length.
            "/api/show",
            post(move |body: axum::Json<serde_json::Value>| {
                let allowed = Arc::clone(&allowed_for_show);
                async move {
                    let model = body
                        .get("model")
                        .and_then(|m| m.as_str())
                        .unwrap_or_default();
                    if !allowed.contains(&model) {
                        return (
                            axum::http::StatusCode::NOT_FOUND,
                            axum::Json(serde_json::json!({"error": "not found"})),
                        )
                            .into_response();
                    }
                    use axum::response::IntoResponse;
                    axum::Json(serde_json::json!({
                        "model_info": {
                            "general.architecture": "llama",
                            "llama.context_length": 4096
                        }
                    }))
                    .into_response()
                }
            }),
        )
        .route(
            "/api/tags",
            get(move || {
                let allowed = Arc::clone(&allowed);
                async move {
                    let m: Vec<_> = allowed
                        .iter()
                        .map(|n| serde_json::json!({"name": n}))
                        .collect();
                    axum::Json(serde_json::json!({"models": m}))
                }
            }),
        )
        .route(
            "/api/chat",
            post(move |body: axum::Json<serde_json::Value>| {
                let allowed = Arc::clone(&allowed_for_chat);
                async move {
                    let model = body
                        .get("model")
                        .and_then(|m| m.as_str())
                        .unwrap_or_default();
                    if !allowed.contains(&model) {
                        return (
                            axum::http::StatusCode::NOT_FOUND,
                            axum::Json(serde_json::json!({
                                "error": format!("model '{model}' not found")
                            })),
                        )
                            .into_response();
                    }
                    let resp = serde_json::json!({
                        "model": model,
                        "message": {"role": "assistant", "content": reply},
                        "done": true,
                        "done_reason": "stop",
                        "prompt_eval_count": 5,
                        "eval_count": 3,
                    });
                    use axum::response::IntoResponse;
                    axum::Json(resp).into_response()
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// Spin up a Mesh node bound to an ephemeral port and return it (already
/// wrapped in Arc) along with its listening socket address.
async fn make_mesh_node(
    name: &'static str,
    ollama_url: String,
) -> (Arc<infermesh_net::mesh::Mesh>, SocketAddr) {
    let backend: Arc<dyn infermesh_core::backend::Backend> =
        Arc::new(OllamaBackend::new(&ollama_url).unwrap());
    make_mesh_node_with_backend(name, backend).await
}

/// Same as `make_mesh_node` but lets the caller inject any Backend impl
/// (OpenAiBackend, a mock backend, etc.) so tests can prove the relay
/// works regardless of which inference server the responding peer runs.
async fn make_mesh_node_with_backend(
    name: &'static str,
    backend: Arc<dyn infermesh_core::backend::Backend>,
) -> (Arc<infermesh_net::mesh::Mesh>, SocketAddr) {
    make_mesh_node_with_backend_and_trust(name, backend, None).await
}

/// Variant that also accepts a trust policy so tests can pin the
/// auth-denied path.
async fn make_mesh_node_with_backend_and_trust(
    name: &'static str,
    backend: Arc<dyn infermesh_core::backend::Backend>,
    trust_policy: Option<Arc<infermesh_core::trust::TrustPolicy>>,
) -> (Arc<infermesh_net::mesh::Mesh>, SocketAddr) {
    let identity = infermesh_crypto::identity::NodeIdentity::generate();
    let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mesh = infermesh_net::mesh::Mesh::new(
        identity,
        bind,
        name.to_string(),
        backend,
        None,
        true,
        infermesh_net::metrics::ScoreWeights::default(),
        trust_policy,
        infermesh_net::transport::TransportTimeouts::default(),
    )
    .await
    .unwrap();
    let addr = mesh.local_addr();
    let mesh = Arc::new(mesh);
    let mesh_listener = Arc::clone(&mesh);
    tokio::spawn(async move {
        mesh_listener.accept_connections().await;
    });
    (mesh, addr)
}

/// End-to-end mesh fallback: A receives a chat request for a model only B
/// has, A's local Ollama returns 404, A relays through the mesh to B which
/// completes the request, and the response is returned to the HTTP caller.
#[tokio::test]
async fn test_chat_falls_back_to_mesh_peer_when_local_lacks_model() {
    init_crypto();

    // Mock Ollamas for both nodes.
    let ollama_a = mock_ollama(vec!["only-on-a"], "from-a").await;
    let ollama_b = mock_ollama(vec!["only-on-b"], "from-b").await;

    // Mesh nodes.
    let (mesh_a, _addr_a) = make_mesh_node("node-a", format!("http://{ollama_a}")).await;
    let (mesh_b, addr_b) = make_mesh_node("node-b", format!("http://{ollama_b}")).await;

    // Tell each node about its local models so the routing logic on the
    // requesting side knows which peer can serve which model.
    mesh_a
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "only-on-a".to_string(),
            parameter_size: None,
            quantization: None,
            ..Default::default()
        }])
        .await;
    mesh_b
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "only-on-b".to_string(),
            parameter_size: None,
            quantization: None,
            ..Default::default()
        }])
        .await;

    // A connects to B using B's invite.
    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    mesh_a.connect_to_peer(&invite).await.unwrap();
    // Allow capability exchange to complete on both sides.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // Build A's HTTP server with mesh attached.
    let state = AppState {
        backend: Arc::new(OllamaBackend::new(&format!("http://{ollama_a}")).unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Ask A for a model only B has. A's local Ollama returns 404; the proxy
    // must route to B via the mesh.
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{proxy_addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "only-on-b",
            "messages": [{"role": "user", "content": "ping"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "mesh fallback request should succeed");
    let body: serde_json::Value = resp.json().await.unwrap();
    let content = body["choices"][0]["message"]["content"].as_str().unwrap();
    assert_eq!(
        content, "from-b",
        "response content must come from peer B's Ollama",
    );
}

/// When the local Ollama is unreachable entirely (502) the proxy should
/// also fall back to mesh peers, not just on 404.
#[tokio::test]
async fn test_chat_falls_back_to_mesh_when_local_ollama_down() {
    init_crypto();

    // Only B has a working Ollama.
    let ollama_b = mock_ollama(vec!["shared-model"], "from-b").await;

    let (mesh_a, _addr_a) = make_mesh_node("node-a", "http://127.0.0.1:1".to_string()).await;
    let (mesh_b, addr_b) = make_mesh_node("node-b", format!("http://{ollama_b}")).await;

    mesh_b
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "shared-model".to_string(),
            parameter_size: None,
            quantization: None,
            ..Default::default()
        }])
        .await;

    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    mesh_a.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let state = AppState {
        backend: Arc::new(OllamaBackend::new("http://127.0.0.1:1").unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{proxy_addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "shared-model",
            "messages": [{"role": "user", "content": "ping"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "downed local Ollama must trigger mesh fallback"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    let content = body["choices"][0]["message"]["content"].as_str().unwrap();
    assert_eq!(content, "from-b");
}

#[tokio::test]
async fn test_chat_n_greater_than_one_rejected_with_400() {
    init_crypto();
    let state = no_mesh_state("http://127.0.0.1:1");
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "anything",
            "messages": [{"role": "user", "content": "hi"}],
            "n": 3
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "unsupported_parameter");
}

#[tokio::test]
async fn test_chat_empty_messages_rejected_with_400() {
    init_crypto();
    // Backend points nowhere reachable: a 400 here proves validation happens
    // up front, before any dispatch to the backend or the mesh.
    let state = no_mesh_state("http://127.0.0.1:1");
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "anything",
            "messages": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "missing_required_parameter");
}

#[tokio::test]
async fn test_completion_empty_prompt_rejected_with_400() {
    init_crypto();
    let state = no_mesh_state("http://127.0.0.1:1");
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/v1/completions"))
        .json(&serde_json::json!({
            "model": "anything",
            "prompt": ""
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "missing_required_parameter");
}

/// #107: a request that names no model is a malformed request, not a missing
/// model. It used to fall through to routing and return 404 model_not_found,
/// which sends the caller looking at the catalog instead of at their request.
#[tokio::test]
async fn test_blank_model_is_400_not_404() {
    init_crypto();
    let state = no_mesh_state("http://127.0.0.1:1");
    let addr = serve(state).await;
    let client = reqwest::Client::new();
    let msgs = serde_json::json!([{"role": "user", "content": "hi"}]);

    for model in ["", "   ", "\t"] {
        let resp = client
            .post(format!("http://{addr}/v1/chat/completions"))
            .json(&serde_json::json!({"model": model, "messages": msgs}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "chat model={model:?}");
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");

        let resp = client
            .post(format!("http://{addr}/v1/completions"))
            .json(&serde_json::json!({"model": model, "prompt": "hi"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "completions model={model:?}");

        let resp = client
            .post(format!("http://{addr}/v1/embeddings"))
            .json(&serde_json::json!({"model": model, "input": "hi"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "embeddings model={model:?}");
    }
}

/// #107: out-of-range sampling parameters were forwarded to the backend, so a
/// negative temperature reached real inference rather than being refused.
#[tokio::test]
async fn test_out_of_range_sampling_is_rejected() {
    init_crypto();
    let state = no_mesh_state("http://127.0.0.1:1");
    let addr = serve(state).await;
    let client = reqwest::Client::new();
    let msgs = serde_json::json!([{"role": "user", "content": "hi"}]);

    for (field, value) in [
        ("temperature", -100.0),
        ("temperature", 2.5),
        ("top_p", -0.1),
        ("top_p", 1.5),
        // These two were forwarded unchecked while the two above were
        // refused, and max_tokens: 0 was accepted and then ignored (#115).
        ("frequency_penalty", 99.0),
        ("presence_penalty", -50.0),
        ("max_tokens", 0.0),
    ] {
        let mut body = serde_json::json!({"model": "m", "messages": msgs});
        body[field] = serde_json::json!(value);
        let resp = client
            .post(format!("http://{addr}/v1/chat/completions"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "{field}={value}");
        let got: serde_json::Value = resp.json().await.unwrap();
        assert!(
            got["error"]["message"].as_str().unwrap().contains(field),
            "message should name the offending field: {got}"
        );
    }

    // In-range values are untouched: these reach routing and fail on the
    // unreachable backend rather than being refused as invalid.
    let resp = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "m", "messages": msgs, "temperature": 0.7, "top_p": 0.9
        }))
        .send()
        .await
        .unwrap();
    assert_ne!(resp.status(), 400, "valid sampling must not be refused");
}

/// #107: whitespace-only input is the same client bug as empty input and
/// should not reach inference. An image-only or tool-call-only message is
/// legitimate content and must still be accepted.
#[tokio::test]
async fn test_blank_content_rejected_but_image_and_tool_calls_accepted() {
    init_crypto();
    let state = no_mesh_state("http://127.0.0.1:1");
    let addr = serve(state).await;
    let client = reqwest::Client::new();

    for content in ["   ", "\t\n"] {
        let resp = client
            .post(format!("http://{addr}/v1/chat/completions"))
            .json(&serde_json::json!({
                "model": "m", "messages": [{"role": "user", "content": content}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "blank chat content {content:?}");
    }

    let resp = client
        .post(format!("http://{addr}/v1/completions"))
        .json(&serde_json::json!({"model": "m", "prompt": "   "}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "blank prompt");

    // An image with no text is a normal vision request.
    let resp = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}}
            ]}]
        }))
        .send()
        .await
        .unwrap();
    assert_ne!(resp.status(), 400, "image-only message must be accepted");

    // An assistant message carrying only tool_calls has null content by
    // design; refusing it would break tool calling.
    let resp = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "m",
            "messages": [{
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_1", "type": "function",
                    "function": {"name": "f", "arguments": "{}"}
                }]
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_ne!(
        resp.status(),
        400,
        "tool_calls-only message must be accepted"
    );
}

/// #107: roles are deliberately passed through rather than checked against a
/// fixed list. The set of valid roles has grown over time and backends accept
/// custom ones, so a hardcoded allowlist here would reject requests the
/// backend would have served.
#[tokio::test]
async fn test_unknown_roles_are_passed_through() {
    init_crypto();
    let state = no_mesh_state("http://127.0.0.1:1");
    let addr = serve(state).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "m", "messages": [{"role": "developer", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_ne!(
        resp.status(),
        400,
        "an unrecognized role must not be refused by the proxy"
    );
}

#[tokio::test]
async fn test_request_id_is_generated_when_absent() {
    init_crypto();
    let state = no_mesh_state("http://localhost:11434");
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let resp = reqwest::get(format!("http://{addr}/health")).await.unwrap();
    let header = resp.headers().get("x-request-id");
    let header = header.expect("x-request-id should be echoed on every response");
    let value = header.to_str().unwrap();
    assert!(
        value.starts_with("req_"),
        "auto-generated id must use the req_ prefix; got {value}",
    );
    assert!(
        value.len() > 4,
        "auto-generated id must contain a uuid suffix",
    );
}

#[tokio::test]
async fn test_request_id_is_honored_when_caller_provides_safe_value() {
    init_crypto();
    let state = no_mesh_state("http://localhost:11434");
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let resp = client
        .get(format!("http://{addr}/health"))
        .header("x-request-id", "caller-trace-abc")
        .send()
        .await
        .unwrap();
    let echoed = resp
        .headers()
        .get("x-request-id")
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(echoed, "caller-trace-abc");
}

#[tokio::test]
async fn test_request_id_unsafe_input_replaced_with_generated_id() {
    init_crypto();
    let state = no_mesh_state("http://localhost:11434");
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Spaces are not in the safe charset; the middleware should ignore the
    // header and generate its own id instead of echoing the unsafe value.
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("http://{addr}/health"))
        .header("x-request-id", "has spaces")
        .send()
        .await
        .unwrap();
    let echoed = resp
        .headers()
        .get("x-request-id")
        .unwrap()
        .to_str()
        .unwrap();
    assert_ne!(echoed, "has spaces");
    assert!(echoed.starts_with("req_"));
}

/// Spin up a mock Ollama that always returns 500 on /api/chat (but lists
/// the model on /api/tags so it still becomes a candidate peer). Used to
/// simulate a peer whose local Ollama is broken so mesh routing has to
/// fail over to a healthy peer.
async fn broken_ollama(models: Vec<&'static str>) -> SocketAddr {
    let allowed: Arc<Vec<&'static str>> = Arc::new(models);

    let app = Router::new()
        .route(
            "/api/tags",
            get(move || {
                let allowed = Arc::clone(&allowed);
                async move {
                    let m: Vec<_> = allowed
                        .iter()
                        .map(|n| serde_json::json!({"name": n}))
                        .collect();
                    axum::Json(serde_json::json!({"models": m}))
                }
            }),
        )
        .route(
            "/api/chat",
            post(|_body: axum::Json<serde_json::Value>| async {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({"error": "ollama crashed"})),
                )
            }),
        )
        .route(
            "/api/generate",
            post(|_body: axum::Json<serde_json::Value>| async {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({"error": "ollama crashed"})),
                )
            }),
        )
        .route(
            "/api/embed",
            post(|_body: axum::Json<serde_json::Value>| async {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({"error": "ollama crashed"})),
                )
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// Chaos coverage for the multi-peer fallback path: two mesh peers both
/// advertise the same model; the first one's Ollama always 500s. The
/// originator must retry against the second peer transparently. This is
/// the cheapest stand-in for "real packet loss" we can build without
/// netem: it forces the routing loop to actually consume its error path
/// and move on to the next candidate.
#[tokio::test]
async fn test_chat_fails_over_to_second_peer_when_first_is_broken() {
    init_crypto();

    let broken_ollama = broken_ollama(vec!["shared-model"]).await;
    let healthy_ollama = mock_ollama(vec!["shared-model"], "from-healthy").await;

    let (mesh_origin, _) = make_mesh_node("origin", "http://127.0.0.1:1".to_string()).await;
    let (mesh_broken, broken_addr) =
        make_mesh_node("broken", format!("http://{broken_ollama}")).await;
    let (mesh_healthy, healthy_addr) =
        make_mesh_node("healthy", format!("http://{healthy_ollama}")).await;

    // Both peers advertise the same model.
    for m in [&mesh_broken, &mesh_healthy] {
        m.update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "shared-model".to_string(),
            parameter_size: None,
            quantization: None,
            ..Default::default()
        }])
        .await;
    }

    // Originator connects to both peers.
    let invite_broken = infermesh_crypto::invite::InviteData::new(
        broken_addr,
        mesh_broken.identity().public_key_bytes(),
    );
    let invite_healthy = infermesh_crypto::invite::InviteData::new(
        healthy_addr,
        mesh_healthy.identity().public_key_bytes(),
    );
    mesh_origin.connect_to_peer(&invite_broken).await.unwrap();
    mesh_origin.connect_to_peer(&invite_healthy).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(mesh_origin.peer_count().await, 2);

    // Build origin's HTTP proxy.
    let state = AppState {
        backend: Arc::new(OllamaBackend::new("http://127.0.0.1:1").unwrap()),
        mesh: Some(Arc::clone(&mesh_origin)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "origin".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Make the request several times. The first peer that's tried is the
    // one with the lowest routing score, which is randomized for ties.
    // After enough trials, both broken-first and healthy-first are likely;
    // either way, the response should come from the healthy peer because
    // routing fails over on the 500.
    let client = reqwest::Client::new();
    let mut successes = 0;
    for _ in 0..3 {
        let resp = client
            .post(format!("http://{proxy_addr}/v1/chat/completions"))
            .json(&serde_json::json!({
                "model": "shared-model",
                "messages": [{"role": "user", "content": "ping"}]
            }))
            .send()
            .await
            .unwrap();
        if resp.status() == 200 {
            let body: serde_json::Value = resp.json().await.unwrap();
            let content = body["choices"][0]["message"]["content"].as_str().unwrap();
            assert_eq!(
                content, "from-healthy",
                "fallback must reach the healthy peer",
            );
            successes += 1;
        }
    }
    assert_eq!(
        successes, 3,
        "every request should succeed via the healthy peer regardless of routing order",
    );
}

/// Spin up a mock OpenAI-compatible server that answers /v1/chat/completions
/// (non-streaming) with a fixed `content` string and /v1/models with the
/// allowed list. The same shape vLLM, llama.cpp, MLX and friends speak.
async fn mock_openai(models: Vec<&'static str>, reply: &'static str) -> SocketAddr {
    use axum::response::IntoResponse;
    let allowed: Arc<Vec<&'static str>> = Arc::new(models);
    let allowed_for_chat = Arc::clone(&allowed);

    let app = Router::new()
        .route(
            "/v1/models",
            get(move || {
                let allowed = Arc::clone(&allowed);
                async move {
                    let data: Vec<_> = allowed
                        .iter()
                        .map(|n| serde_json::json!({"id": n, "object": "model"}))
                        .collect();
                    axum::Json(serde_json::json!({"object": "list", "data": data}))
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |body: axum::Json<serde_json::Value>| {
                let allowed = Arc::clone(&allowed_for_chat);
                async move {
                    let model = body
                        .get("model")
                        .and_then(|m| m.as_str())
                        .unwrap_or_default();
                    if !allowed.contains(&model) {
                        return (
                            axum::http::StatusCode::NOT_FOUND,
                            axum::Json(serde_json::json!({
                                "error": {"message": format!("model '{model}' not found")}
                            })),
                        )
                            .into_response();
                    }
                    let resp = serde_json::json!({
                        "id": "chatcmpl-test",
                        "object": "chat.completion",
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": reply},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
                    });
                    axum::Json(resp).into_response()
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// Cross-backend relay: peer A runs an OllamaBackend (and asks for a model
/// only B has) while peer B runs an OpenAiBackend pointed at a mock
/// OpenAI-compatible server. A's HTTP proxy must relay the Ollama-shaped
/// chat request over QUIC to B, B's relay handler must translate it to
/// OpenAI's /v1/chat/completions, and the response must round-trip back
/// to the original HTTP caller as a valid OpenAI chat completion.
#[tokio::test]
async fn test_relay_works_across_heterogeneous_backends() {
    init_crypto();

    // Mock servers: A speaks Ollama, B speaks OpenAI. A's local server
    // does not know the requested model so the proxy will fall back to
    // the mesh peer that does (B).
    let ollama_a = mock_ollama(vec!["only-on-a"], "from-a").await;
    let openai_b = mock_openai(vec!["only-on-b"], "from-openai-b").await;

    // Mesh nodes. B explicitly uses OpenAiBackend so its relay handler
    // dispatches Ollama-shaped requests through the OpenAI translation
    // path rather than re-issuing them against /api/chat.
    let (mesh_a, _addr_a) = make_mesh_node("node-a", format!("http://{ollama_a}")).await;
    let openai_backend: Arc<dyn infermesh_core::backend::Backend> = Arc::new(
        infermesh_core::backend_openai::OpenAiBackend::new(&format!("http://{openai_b}")).unwrap(),
    );
    let (mesh_b, addr_b) = make_mesh_node_with_backend("node-b", openai_backend).await;

    mesh_a
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "only-on-a".to_string(),
            parameter_size: None,
            quantization: None,
            ..Default::default()
        }])
        .await;
    mesh_b
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "only-on-b".to_string(),
            parameter_size: None,
            quantization: None,
            ..Default::default()
        }])
        .await;

    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    mesh_a.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let state = AppState {
        backend: Arc::new(OllamaBackend::new(&format!("http://{ollama_a}")).unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{proxy_addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "only-on-b",
            "messages": [{"role": "user", "content": "ping"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "cross-backend relay request should succeed",
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    let content = body["choices"][0]["message"]["content"].as_str().unwrap();
    assert_eq!(
        content, "from-openai-b",
        "response must come from peer B's OpenAI-compatible backend",
    );
}

/// Trust policy: peer B locks down (default_allow=false) with no grants
/// for peer A's pubkey, so when A asks B (via mesh relay) for a model
/// only B has, B's relay handler must refuse the request rather than
/// dispatching it to the local backend. The proxy on A surfaces a 5xx
/// because the QUIC stream was reset by the responder.
#[tokio::test]
async fn test_relay_denied_by_responder_trust_policy() {
    init_crypto();

    let ollama_a = mock_ollama(vec!["only-on-a"], "from-a").await;
    let ollama_b = mock_ollama(vec!["only-on-b"], "from-b").await;

    let (mesh_a, _addr_a) = make_mesh_node("node-a", format!("http://{ollama_a}")).await;

    // B starts open, so A learns that B serves the model. B is switched to
    // deny-all further down, after A has that advertisement.
    //
    // The order matters. A node only advertises to a peer what the policy
    // lets that peer use, so a B that denied A from the start would never
    // tell A about the model and A would answer 404 without asking (see
    // denied_peer_is_not_told_what_it_may_not_use). The refusal this test
    // is about happens in the window where the advertisement A holds is
    // older than B's policy, which is exactly when request-time enforcement
    // is the only thing standing.
    let backend_b: Arc<dyn infermesh_core::backend::Backend> =
        Arc::new(OllamaBackend::new(&format!("http://{ollama_b}")).unwrap());
    let (mesh_b, addr_b) = make_mesh_node_with_backend_and_trust("node-b", backend_b, None).await;

    mesh_a
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "only-on-a".to_string(),
            parameter_size: None,
            quantization: None,
            ..Default::default()
        }])
        .await;
    mesh_b
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "only-on-b".to_string(),
            parameter_size: None,
            quantization: None,
            ..Default::default()
        }])
        .await;

    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    mesh_a.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // Deny everyone, without re-advertising: A still believes B will serve.
    mesh_b
        .set_and_save_trust_policy(infermesh_core::trust::TrustPolicy::deny_all())
        .unwrap();

    let state = AppState {
        backend: Arc::new(OllamaBackend::new(&format!("http://{ollama_a}")).unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{proxy_addr}/v1/embeddings"))
        .json(&serde_json::json!({
            "model": "only-on-b",
            "input": "denied please"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::FORBIDDEN,
        "deny should surface as 403, not the generic 502",
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"].as_str().unwrap(), "permission_denied",);

    // The same refusal on the streaming paths. These used to surface the raw
    // transport error, "stream reset by peer: error 1", as a 502 (#142), so
    // whether a denial was reported as one depended on `stream`.
    for (path, body) in [
        (
            "/v1/chat/completions",
            serde_json::json!({
                "model": "only-on-b",
                "messages": [{"role": "user", "content": "hi"}]
            }),
        ),
        (
            "/v1/completions",
            serde_json::json!({ "model": "only-on-b", "prompt": "hi" }),
        ),
    ] {
        let mut answers = Vec::new();
        for stream in [false, true] {
            let mut body = body.clone();
            body["stream"] = serde_json::json!(stream);
            let resp = client
                .post(format!("http://{proxy_addr}{path}"))
                .json(&body)
                .send()
                .await
                .unwrap();
            let status = resp.status();
            let err: serde_json::Value = resp.json().await.unwrap();
            assert_eq!(status, 403, "{path} stream={stream}: {err}");
            assert_eq!(err["error"]["type"], "permission_denied", "{path}");
            answers.push(err);
        }
        assert_eq!(
            answers[0], answers[1],
            "{path}: streaming and non-streaming must report a denial identically"
        );
    }
}

/// Rate-limited relay: peer B grants peer A access to `only-on-b` but
/// caps the rate at 1 request per minute. The first relay succeeds;
/// the second hits the bucket and returns 429.
#[tokio::test]
async fn test_relay_rate_limit_returns_429_after_quota() {
    init_crypto();

    let ollama_b = mock_ollama(vec!["only-on-b"], "from-b").await;

    let (mesh_a, _addr_a) = make_mesh_node("node-a", "http://127.0.0.1:1".into()).await;
    let a_key = mesh_a.identity().public_key_bytes();

    let policy = infermesh_core::trust::TrustPolicy {
        default_allow: false,
        grants: vec![infermesh_core::trust::TrustGrant {
            peer: infermesh_core::trust::hex_encode_32(&a_key),
            models: vec!["only-on-b".into()],
            rate_per_minute: Some(1),
            expires_at: None,
            note: None,
            allow_pull: false,
        }],
    };
    let backend_b: Arc<dyn infermesh_core::backend::Backend> =
        Arc::new(OllamaBackend::new(&format!("http://{ollama_b}")).unwrap());
    let (mesh_b, addr_b) =
        make_mesh_node_with_backend_and_trust("node-b", backend_b, Some(Arc::new(policy))).await;

    mesh_b
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "only-on-b".to_string(),
            parameter_size: None,
            quantization: None,
            ..Default::default()
        }])
        .await;

    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    mesh_a.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let state = AppState {
        backend: Arc::new(OllamaBackend::new("http://127.0.0.1:1").unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let body = serde_json::json!({
        "model": "only-on-b",
        "messages": [{"role": "user", "content": "ping"}]
    });

    let first = client
        .post(format!("http://{proxy_addr}/v1/chat/completions"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200, "first request must succeed");

    let second = client
        .post(format!("http://{proxy_addr}/v1/chat/completions"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        second.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "second request inside the 1/min window must 429",
    );
    let err: serde_json::Value = second.json().await.unwrap();
    assert_eq!(
        err["error"]["type"].as_str().unwrap(),
        "rate_limit_exceeded"
    );

    // Still inside the window, now streaming. A client that streams must be
    // told to back off too, not handed a 502 (#142).
    let mut streamed = body.clone();
    streamed["stream"] = serde_json::json!(true);
    let third = client
        .post(format!("http://{proxy_addr}/v1/chat/completions"))
        .json(&streamed)
        .send()
        .await
        .unwrap();
    assert_eq!(
        third.status(),
        429,
        "a streamed request is rate limited as 429"
    );
    let err: serde_json::Value = third.json().await.unwrap();
    assert_eq!(err["error"]["type"], "rate_limit_exceeded");
}

/// Same as the deny test but with an explicit grant for peer A. The
/// request must succeed.
#[tokio::test]
async fn test_relay_allowed_by_explicit_grant() {
    init_crypto();

    let ollama_a = mock_ollama(vec!["only-on-a"], "from-a").await;
    let ollama_b = mock_ollama(vec!["only-on-b"], "from-b").await;

    let (mesh_a, _addr_a) = make_mesh_node("node-a", format!("http://{ollama_a}")).await;
    let a_key = mesh_a.identity().public_key_bytes();

    // B's policy is locked-down BUT contains an explicit grant for A
    // covering the requested model.
    let policy = infermesh_core::trust::TrustPolicy {
        default_allow: false,
        grants: vec![infermesh_core::trust::TrustGrant {
            peer: infermesh_core::trust::hex_encode_32(&a_key),
            models: vec!["only-on-b".into()],
            rate_per_minute: None,
            expires_at: None,
            note: Some("test grant".into()),
            allow_pull: false,
        }],
    };
    let backend_b: Arc<dyn infermesh_core::backend::Backend> =
        Arc::new(OllamaBackend::new(&format!("http://{ollama_b}")).unwrap());
    let (mesh_b, addr_b) =
        make_mesh_node_with_backend_and_trust("node-b", backend_b, Some(Arc::new(policy))).await;

    mesh_b
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "only-on-b".to_string(),
            parameter_size: None,
            quantization: None,
            ..Default::default()
        }])
        .await;

    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    mesh_a.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let state = AppState {
        backend: Arc::new(OllamaBackend::new(&format!("http://{ollama_a}")).unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{proxy_addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "only-on-b",
            "messages": [{"role": "user", "content": "ping"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "grant should let the relay request succeed",
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"].as_str().unwrap(),
        "from-b",
    );
}

#[tokio::test]
async fn test_models_catalog_exposes_mesh_providers_and_capabilities() {
    init_crypto();

    // A serves one local model; peer B advertises a vision model.
    let ollama_a = mock_ollama(vec!["llama3:8b"], "x").await;
    let (mesh_a, _addr_a) = make_mesh_node("node-a", format!("http://{ollama_a}")).await;
    let (mesh_b, addr_b) = make_mesh_node("node-b", format!("http://{ollama_a}")).await;

    mesh_b
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "llava:7b".to_string(),
            family: Some("llava".to_string()),
            capabilities: vec![infermesh_core::capability::CAP_VISION.to_string()],
            ..Default::default()
        }])
        .await;

    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    mesh_a.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let state = AppState {
        backend: Arc::new(OllamaBackend::new(&format!("http://{ollama_a}")).unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let body: serde_json::Value = reqwest::get(format!("http://{addr}/v1/models"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let data = body["data"].as_array().unwrap();

    let local = data
        .iter()
        .find(|m| m["id"] == "llama3:8b")
        .expect("local model listed");
    assert_eq!(local["infermesh"]["providers"][0], "local");

    let vision = data
        .iter()
        .find(|m| m["id"] == "llava:7b")
        .expect("peer's vision model listed in the catalog");
    let providers: Vec<&str> = vision["infermesh"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    assert!(
        providers.contains(&"mesh:node-b"),
        "vision model should advertise node-b as a provider, got {providers:?}"
    );
    assert_eq!(vision["infermesh"]["capabilities"][0], "vision");
    assert_eq!(vision["infermesh"]["family"], "llava");
}

#[tokio::test]
async fn test_capability_routing_prefers_vision_peer() {
    init_crypto();

    let ollama = mock_ollama(vec!["shared"], "x").await;
    let (mesh_a, _a) = make_mesh_node("node-a", format!("http://{ollama}")).await;
    let (mesh_vision, addr_v) = make_mesh_node("node-vision", format!("http://{ollama}")).await;
    let (mesh_text, addr_t) = make_mesh_node("node-text", format!("http://{ollama}")).await;

    // Both peers advertise the same model name; only one is vision-capable.
    mesh_vision
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "shared".to_string(),
            capabilities: vec![infermesh_core::capability::CAP_VISION.to_string()],
            ..Default::default()
        }])
        .await;
    mesh_text
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "shared".to_string(),
            ..Default::default()
        }])
        .await;

    for (addr, mesh) in [(addr_v, &mesh_vision), (addr_t, &mesh_text)] {
        let invite =
            infermesh_crypto::invite::InviteData::new(addr, mesh.identity().public_key_bytes());
        mesh_a.connect_to_peer(&invite).await.unwrap();
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // A request needing vision must resolve to the vision peer only.
    let vision_only = mesh_a
        .find_peers_for_model_with_caps("shared", &[infermesh_core::capability::CAP_VISION])
        .await;
    assert_eq!(vision_only.len(), 1, "only the vision peer should match");
    assert_eq!(vision_only[0].capabilities.node_name, "node-vision");

    // With no capability requirement, both peers are candidates.
    let all = mesh_a.find_peers_for_model_with_caps("shared", &[]).await;
    assert_eq!(all.len(), 2, "both peers serve the model by name");
}

#[tokio::test]
async fn test_status_records_mesh_routing_decision() {
    init_crypto();

    let ollama_a = mock_ollama(vec!["only-on-a"], "from-a").await;
    let ollama_b = mock_ollama(vec!["only-on-b"], "from-b").await;
    let (mesh_a, _addr_a) = make_mesh_node("node-a", format!("http://{ollama_a}")).await;
    let (mesh_b, addr_b) = make_mesh_node("node-b", format!("http://{ollama_b}")).await;

    mesh_b
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "only-on-b".to_string(),
            ..Default::default()
        }])
        .await;

    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    mesh_a.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let state = AppState {
        backend: Arc::new(OllamaBackend::new(&format!("http://{ollama_a}")).unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    // Route a request that only B can serve.
    let chat = client
        .post(format!("http://{proxy_addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "only-on-b",
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(chat.status(), 200);

    // The routing decision must now show up in /v1/status.
    let status: serde_json::Value = client
        .get(format!("http://{proxy_addr}/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let routes = status["recent_routes"].as_array().unwrap();
    assert_eq!(routes.len(), 1, "one routing decision recorded");
    assert_eq!(routes[0]["model"], "only-on-b");
    assert_eq!(routes[0]["peer"], "node-b");
    assert_eq!(routes[0]["ok"], true);
    assert_eq!(status["total_mesh_requests"], 1);

    // The total is for the life of the daemon, not of the connection. It was
    // a sum over the peers connected right now, so it dropped to zero when
    // the peer went away while the routing log still listed the request
    // (#147).
    let fingerprint = status["peers"][0]["fingerprint"].as_str().unwrap();
    let removed = client
        .delete(format!("http://{proxy_addr}/v1/peers/{fingerprint}"))
        .send()
        .await
        .unwrap();
    assert!(removed.status().is_success(), "{}", removed.status());
    let status: serde_json::Value = client
        .get(format!("http://{proxy_addr}/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["peer_count"], 0, "the peer is gone");
    assert_eq!(
        status["total_mesh_requests"], 1,
        "the total must survive the peer disconnecting"
    );
    assert_eq!(status["recent_routes"].as_array().unwrap().len(), 1);
}

/// Spin up an auth-enabled proxy (no mesh) against a mock Ollama and return
/// its address.
async fn auth_server(ollama_url: &str, auth: AuthConfig) -> SocketAddr {
    auth_server_with_metrics(ollama_url, auth, MetricsConfig::default()).await
}

/// As `auth_server`, but with an explicit `[metrics]` section. The router is
/// built through `MetricsConfig::requires_auth` exactly as the daemon does, so
/// these tests exercise the real resolution rather than a hand-set flag.
async fn auth_server_with_metrics(
    ollama_url: &str,
    auth: AuthConfig,
    metrics: MetricsConfig,
) -> SocketAddr {
    let auth_state = Arc::new(AuthState::from_config(&auth));
    let metrics_require_auth = metrics.requires_auth(auth_state.is_enabled());
    let state = AppState {
        backend: Arc::new(OllamaBackend::new(ollama_url).unwrap()),
        mesh: None,
        auth: auth_state,
        node_name: "test-node".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            metrics_require_auth,
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

fn key(name: &str, secret: &str, rate: Option<u32>) -> ApiKeyConfig {
    ApiKeyConfig {
        name: name.to_string(),
        key: secret.to_string(),
        rate_per_minute: rate,
        scope: None,
    }
}

/// A named key granted the admin scope. Plain `key()` entries are limited to
/// inference, as an entry with no `scope` is in a real config.
fn admin_key(name: &str, secret: &str) -> ApiKeyConfig {
    ApiKeyConfig {
        scope: Some("admin".to_string()),
        ..key(name, secret, None)
    }
}

/// Multiple named keys each authenticate, a wrong/absent token is rejected,
/// and per-key request counts are attributed on /v1/status.
#[tokio::test]
async fn test_multi_key_auth_and_per_key_attribution() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let auth = AuthConfig {
        api_key: None,
        keys: vec![
            key("alice", "sk-alice", None),
            key("bob", "sk-bob", None),
            admin_key("ops", "sk-ops"),
        ],
    };
    let addr = auth_server(&format!("http://{ollama}"), auth).await;
    let client = reqwest::Client::new();
    let models = format!("http://{addr}/v1/models");

    // No token and wrong token are both rejected.
    let r = client.get(&models).send().await.unwrap();
    assert_eq!(r.status(), 401, "missing token must be 401");
    let r = client
        .get(&models)
        .bearer_auth("nope")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401, "wrong token must be 401");

    // Both configured keys authenticate.
    let r = client
        .get(&models)
        .bearer_auth("sk-alice")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "alice authenticates");
    for _ in 0..2 {
        let r = client
            .get(&models)
            .bearer_auth("sk-bob")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "bob authenticates");
    }

    // /v1/status surfaces per-key attribution to an admin key. Usage of every
    // key is exactly what an inference key must not see, so this reads it as
    // ops rather than as alice. alice == 1 (the models call), bob == 2.
    let r = client
        .get(format!("http://{addr}/v1/status"))
        .bearer_auth("sk-ops")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: serde_json::Value = r.json().await.unwrap();
    let keys = body["auth_keys"].as_array().expect("auth_keys present");
    let count = |name: &str| -> u64 {
        keys.iter()
            .find(|k| k["name"] == name)
            .unwrap_or_else(|| panic!("key {name} missing"))["requests"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(
        count("alice"),
        1,
        "alice attributed exactly the models call"
    );
    assert_eq!(count("bob"), 2, "bob attributed exactly two calls");
}

/// The legacy single `api_key` form still works and is attributed as
/// "default".
#[tokio::test]
async fn test_legacy_single_api_key_still_authenticates() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let auth = AuthConfig {
        api_key: Some("legacy-secret".to_string()),
        keys: vec![],
    };
    let addr = auth_server(&format!("http://{ollama}"), auth).await;
    let client = reqwest::Client::new();
    let models = format!("http://{addr}/v1/models");

    assert_eq!(
        client.get(&models).send().await.unwrap().status(),
        401,
        "no token rejected"
    );
    assert_eq!(
        client
            .get(&models)
            .bearer_auth("legacy-secret")
            .send()
            .await
            .unwrap()
            .status(),
        200,
        "legacy key accepted"
    );
}

/// A per-key quota returns 429 once the bucket is drained.
#[tokio::test]
async fn test_per_key_quota_returns_429() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let auth = AuthConfig {
        api_key: None,
        keys: vec![key("capped", "sk-capped", Some(2))],
    };
    let addr = auth_server(&format!("http://{ollama}"), auth).await;
    let client = reqwest::Client::new();
    let models = format!("http://{addr}/v1/models");

    // Bucket starts full at cap=2: two admitted, the third over quota.
    let mut statuses = Vec::new();
    for _ in 0..3 {
        let s = client
            .get(&models)
            .bearer_auth("sk-capped")
            .send()
            .await
            .unwrap()
            .status()
            .as_u16();
        statuses.push(s);
    }
    assert_eq!(
        statuses,
        vec![200, 200, 429],
        "third request over quota is 429"
    );
}

/// A completed chat request attributes its prompt/completion token counts to
/// the calling key, visible on /v1/status.
#[tokio::test]
async fn test_token_usage_attributed_per_key() {
    init_crypto();
    // mock_ollama's /api/chat reports prompt_eval_count=5, eval_count=3.
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let auth = AuthConfig {
        api_key: None,
        keys: vec![key("alice", "sk-alice", None), admin_key("ops", "sk-ops")],
    };
    let addr = auth_server(&format!("http://{ollama}"), auth).await;
    let client = reqwest::Client::new();

    let r = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .bearer_auth("sk-alice")
        .json(&serde_json::json!({
            "model": "m1",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "chat request succeeds");

    let r = client
        .get(format!("http://{addr}/v1/status"))
        .bearer_auth("sk-ops")
        .send()
        .await
        .unwrap();
    let body: serde_json::Value = r.json().await.unwrap();
    let k = body["auth_keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["name"] == "alice")
        .expect("alice present");
    assert_eq!(
        k["prompt_tokens"].as_u64().unwrap(),
        5,
        "prompt tokens attributed"
    );
    assert_eq!(
        k["completion_tokens"].as_u64().unwrap(),
        3,
        "completion tokens attributed"
    );
}

/// /v1/models surfaces the model's context length (from /api/show) in the
/// infermesh catalog extension.
#[tokio::test]
async fn test_models_catalog_exposes_context_length() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let state = no_mesh_state(&format!("http://{ollama}"));
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let body: serde_json::Value = reqwest::get(format!("http://{addr}/v1/models"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entry = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "m1")
        .expect("m1 present");
    assert_eq!(
        entry["infermesh"]["context_length"].as_u64().unwrap(),
        4096,
        "context length surfaced in the infermesh extension"
    );
}

/// Regression for #87: a node must be able to relay to a peer that dialed IT,
/// not only to peers it dialed. Here B connects to A (A is the acceptor), and
/// a request to A for a model only B has must relay to B. Before the fix the
/// acceptor's outbound-stream loop dropped Relay streams, so this returned
/// EOF/502.
#[tokio::test]
async fn test_hub_relays_to_spoke_that_dialed_it() {
    init_crypto();

    let ollama_a = mock_ollama(vec!["only-on-a"], "from-a").await;
    let ollama_b = mock_ollama(vec!["only-on-b"], "from-b").await;

    let (mesh_a, addr_a) = make_mesh_node("node-a", format!("http://{ollama_a}")).await;
    let (mesh_b, _addr_b) = make_mesh_node("node-b", format!("http://{ollama_b}")).await;

    mesh_a
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "only-on-a".to_string(),
            ..Default::default()
        }])
        .await;
    mesh_b
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "only-on-b".to_string(),
            ..Default::default()
        }])
        .await;

    // B dials A: A is the acceptor of this connection.
    let invite_a =
        infermesh_crypto::invite::InviteData::new(addr_a, mesh_a.identity().public_key_bytes());
    mesh_b.connect_to_peer(&invite_a).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    // A's HTTP server.
    let state = AppState {
        backend: Arc::new(OllamaBackend::new(&format!("http://{ollama_a}")).unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Ask A for a model only B has. A must relay to B (the peer that dialed A).
    let resp = reqwest::Client::new()
        .post(format!("http://{proxy_addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "only-on-b",
            "messages": [{"role": "user", "content": "ping"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "hub must relay to the spoke that dialed it (regression #87)"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"], "from-b",
        "response must come from peer B via acceptor->dialer relay"
    );
}

/// A mock Ollama whose /api/chat returns an empty 200 body: the peer opens the
/// relay stream but yields no tokens (models it via an empty response).
async fn mock_ollama_empty_chat(model: &'static str) -> SocketAddr {
    let app = Router::new()
        .route(
            "/api/tags",
            get(
                move || async move { axum::Json(serde_json::json!({"models": [{"name": model}]})) },
            ),
        )
        .route(
            "/api/chat",
            post(move || async move {
                // 200 with an empty body: stream opens, no NDJSON ever arrives.
                axum::http::Response::builder()
                    .status(200)
                    .body(axum::body::Body::empty())
                    .unwrap()
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// Regression for #89: a streaming request to a mesh peer that opens the relay
/// stream but yields nothing must surface a failover-able error, not a 200 SSE
/// stream with no tokens. Here the only peer yields nothing, so the request
/// fails (502) instead of handing the client a broken stream.
#[tokio::test]
async fn test_streaming_relay_empty_peer_is_error_not_broken_stream() {
    init_crypto();

    let ollama_a = mock_ollama(vec!["only-on-a"], "from-a").await;
    let empty_b = mock_ollama_empty_chat("shared").await;

    let (mesh_a, _addr_a) = make_mesh_node("node-a", format!("http://{ollama_a}")).await;
    let (mesh_b, addr_b) = make_mesh_node("node-b", format!("http://{empty_b}")).await;

    mesh_b
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "shared".to_string(),
            ..Default::default()
        }])
        .await;

    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    mesh_a.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    let state = AppState {
        backend: Arc::new(OllamaBackend::new(&format!("http://{ollama_a}")).unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let resp = reqwest::Client::new()
        .post(format!("http://{proxy_addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "shared",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_ne!(
        resp.status(),
        200,
        "a peer that yields nothing must be a failover-able error, not a 200 broken stream (#89)"
    );
}

/// A mock Ollama exposing /api/pull that streams two NDJSON progress lines,
/// modeling `ollama pull`'s manifest-then-success sequence.
async fn mock_ollama_with_pull() -> SocketAddr {
    let app = Router::new().route(
        "/api/pull",
        post(|_body: axum::Json<serde_json::Value>| async {
            use axum::response::IntoResponse;
            (
                [(axum::http::header::CONTENT_TYPE, "application/x-ndjson")],
                "{\"status\":\"pulling manifest\"}\n{\"status\":\"success\"}\n",
            )
                .into_response()
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// #95: `POST /v1/models/pull` with a target peer relays the pull to that
/// peer's backend and streams its progress NDJSON back to the caller.
#[tokio::test]
async fn test_models_pull_relays_progress_from_peer() {
    init_crypto();

    let ollama_b = mock_ollama_with_pull().await;
    // A's own backend is unreachable; the pull must run on B, not locally.
    let (mesh_a, _addr_a) = make_mesh_node("node-a", "http://127.0.0.1:1".to_string()).await;
    // B lets A provision models on it. Without this grant the pull is refused.
    let (mesh_b, addr_b) = make_pull_node(
        "node-b",
        format!("http://{ollama_b}"),
        pull_policy_for(&[(&mesh_a, &["*"], true)]),
    )
    .await;

    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    mesh_a.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    let state = AppState {
        backend: Arc::new(OllamaBackend::new("http://127.0.0.1:1").unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let resp = reqwest::Client::new()
        .post(format!("http://{proxy_addr}/v1/models/pull"))
        .json(&serde_json::json!({ "model": "qwen2.5-coder", "peer": "node-b" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "pull request should succeed");
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("pulling manifest"),
        "progress from peer B must be relayed through: {body}"
    );
    assert!(
        body.contains("success"),
        "final status from peer B must be relayed through: {body}"
    );
}

/// A pull request to a node with no mesh has no peer to pull on and is
/// rejected up front rather than attempted locally.
#[tokio::test]
async fn test_models_pull_without_mesh_is_rejected() {
    init_crypto();
    let state = no_mesh_state("http://127.0.0.1:1");
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/models/pull"))
        .json(&serde_json::json!({ "model": "qwen2.5-coder", "anywhere": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
}

/// A pull naming a peer that is not connected is a 404, not a hang or a
/// generic 502.
#[tokio::test]
async fn test_models_pull_unknown_peer_is_404() {
    init_crypto();

    let (mesh_a, _addr_a) = make_mesh_node("node-a", "http://127.0.0.1:1".to_string()).await;
    let state = AppState {
        backend: Arc::new(OllamaBackend::new("http://127.0.0.1:1").unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/models/pull"))
        .json(&serde_json::json!({ "model": "qwen2.5-coder", "peer": "ghost-node" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

/// #92: `POST /v1/peers` connects a running daemon to a new peer at runtime.
/// Node A, already up with an empty mesh, is handed B's invite over HTTP and
/// must dial B without a restart, growing its peer count to 1.
#[tokio::test]
async fn test_add_peer_at_runtime_connects_without_restart() {
    init_crypto();

    let ollama_b = mock_ollama(vec!["only-on-b"], "from-b").await;
    let (mesh_a, _addr_a) = make_mesh_node("node-a", "http://127.0.0.1:1".to_string()).await;
    let (mesh_b, addr_b) = make_mesh_node("node-b", format!("http://{ollama_b}")).await;

    // A starts with no peers.
    assert_eq!(mesh_a.peer_count().await, 0);

    let state = AppState {
        backend: Arc::new(OllamaBackend::new("http://127.0.0.1:1").unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Hand A the invite B would print from `infermesh invite create`.
    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    let code = invite.encode().unwrap();

    let resp = reqwest::Client::new()
        .post(format!("http://{proxy_addr}/v1/peers"))
        .json(&serde_json::json!({ "invite": code }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "runtime peer add should succeed");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["connected"], true);

    // The daemon is now connected to B without ever restarting.
    assert_eq!(
        mesh_a.peer_count().await,
        1,
        "the running node must have dialed the new peer"
    );
}

/// A runtime peer add on a node with no mesh is rejected, not silently
/// swallowed.
#[tokio::test]
async fn test_add_peer_without_mesh_is_rejected() {
    init_crypto();
    let state = no_mesh_state("http://127.0.0.1:1");
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/peers"))
        .json(&serde_json::json!({ "invite": "mesh3-whatever" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

/// A malformed invite is a clean 400, not a 500 or a hang.
#[tokio::test]
async fn test_add_peer_rejects_garbage_invite() {
    init_crypto();

    let (mesh_a, _addr_a) = make_mesh_node("node-a", "http://127.0.0.1:1".to_string()).await;
    let state = AppState {
        backend: Arc::new(OllamaBackend::new("http://127.0.0.1:1").unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/peers"))
        .json(&serde_json::json!({ "invite": "not-a-real-invite" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
}

/// Spin up node A's HTTP proxy with its mesh attached, returning the proxy
/// address. Shared by the console-endpoint tests below.
async fn serve_node_proxy(mesh: Arc<infermesh_net::mesh::Mesh>, name: &'static str) -> SocketAddr {
    let state = AppState {
        backend: Arc::new(OllamaBackend::new("http://127.0.0.1:1").unwrap()),
        mesh: Some(mesh),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: name.to_string(),
    };
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// #93: `POST /v1/invite` mints a code that decodes back to this node's key.
#[tokio::test]
async fn test_create_invite_returns_this_nodes_key() {
    init_crypto();
    let (mesh_a, _addr_a) = make_mesh_node("node-a", "http://127.0.0.1:1".to_string()).await;
    let expected = mesh_a.identity().public_key_bytes();
    let proxy = serve_node_proxy(Arc::clone(&mesh_a), "node-a").await;

    let resp = reqwest::Client::new()
        .post(format!("http://{proxy}/v1/invite"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let code = body["invite"].as_str().unwrap();
    let invite = infermesh_crypto::invite::InviteData::decode(code).unwrap();
    assert_eq!(
        invite.public_key, expected,
        "the invite must carry this node's public key"
    );
}

/// #101: an `expires_hours` that would overflow the expiry computation must be
/// refused, not wrapped into a timestamp in the past. The wrapped value used to
/// come back as a 200 carrying an invite dated 2023 that no peer would redeem.
#[tokio::test]
async fn test_create_invite_rejects_overflowing_expiry() {
    init_crypto();
    let (mesh_a, _addr_a) = make_mesh_node("node-a", "http://127.0.0.1:1".to_string()).await;
    let proxy = serve_node_proxy(Arc::clone(&mesh_a), "node-a").await;
    let client = reqwest::Client::new();

    for hours in [5_124_095_576_000_000_u64, u64::MAX] {
        let resp = client
            .post(format!("http://{proxy}/v1/invite"))
            .json(&serde_json::json!({ "expires_hours": hours }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "expires_hours={hours} must be refused");
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");
    }

    // Zero is the same mistake from the other end: an invite that expires
    // the second it is minted (#143).
    let resp = client
        .post(format!("http://{proxy}/v1/invite"))
        .json(&serde_json::json!({ "expires_hours": 0 }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "a zero-hour invite is already expired");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("at least 1 hour"),
        "{body}"
    );

    // A sane lifetime still works, and lands in the future.
    let resp = client
        .post(format!("http://{proxy}/v1/invite"))
        .json(&serde_json::json!({ "expires_hours": 24 }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let expires_at = body["expires_at"].as_u64().unwrap();
    assert!(
        expires_at > now,
        "a 24h invite must expire in the future, got {expires_at} vs now {now}"
    );
    // And it must actually decode, which is what the wrapped value failed.
    let code = body["invite"].as_str().unwrap();
    infermesh_crypto::invite::InviteData::decode(code).expect("invite must be redeemable");

    // With no addr the node can only offer loopback, since its listener is
    // bound to a wildcard. It says so, on the port it really listens on.
    assert_eq!(body["local_only"], true, "{body}");
    assert_eq!(
        body["addr"],
        format!("127.0.0.1:{}", mesh_a.local_addr().port())
    );
    // An address another machine could dial is not flagged.
    let body: serde_json::Value = client
        .post(format!("http://{proxy}/v1/invite"))
        .json(&serde_json::json!({ "addr": "192.168.1.42:9990" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["local_only"], false, "{body}");
}

/// #103: when the only peer that serves a model has a broken backend, the
/// caller must be told the peer's backend failed, not handed a JSON parse
/// error. Before the reset codes, the responder dropped the stream and this
/// surfaced as "Invalid peer response: EOF while parsing a value at line 1
/// column 0", which points at the wire rather than at the failing machine.
#[tokio::test]
async fn test_peer_backend_failure_is_reported_as_such() {
    init_crypto();

    // A has no local backend; B advertises "only-on-b" but 500s on every chat.
    let broken_b = broken_ollama(vec!["only-on-b"]).await;
    let (mesh_a, _addr_a) = make_mesh_node("node-a", "http://127.0.0.1:1".to_string()).await;
    let (mesh_b, addr_b) = make_mesh_node("node-b", format!("http://{broken_b}")).await;

    mesh_b
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "only-on-b".to_string(),
            ..Default::default()
        }])
        .await;

    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    mesh_a.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    let proxy = serve_node_proxy(Arc::clone(&mesh_a), "node-a").await;
    let resp = reqwest::Client::new()
        .post(format!("http://{proxy}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "only-on-b",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 502);
    let body: serde_json::Value = resp.json().await.unwrap();
    let msg = body["error"]["message"].as_str().unwrap();
    assert!(
        msg.contains("backend failed"),
        "error must say the peer's backend failed, got: {msg}"
    );
    assert!(
        msg.contains("node-b"),
        "error must name the failing peer, got: {msg}"
    );
    assert!(
        !msg.contains("EOF while parsing"),
        "the misleading parse error must be gone, got: {msg}"
    );

    // The streaming path gave "Mesh relay read error: stream reset by peer:
    // error 3" for the same failure (#142). It is what the console shows in
    // the chat thread, since the console always streams.
    let resp = reqwest::Client::new()
        .post(format!("http://{proxy}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "only-on-b",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 502);
    let body: serde_json::Value = resp.json().await.unwrap();
    let streamed = body["error"]["message"].as_str().unwrap();
    assert_eq!(
        streamed, msg,
        "streaming must report a peer backend failure in the same words"
    );
    assert!(!streamed.contains("stream reset"), "{streamed}");
}

/// #93: `DELETE /v1/peers/{fingerprint}` disconnects a peer at runtime.
#[tokio::test]
async fn test_remove_peer_disconnects_at_runtime() {
    init_crypto();
    let ollama_b = mock_ollama(vec!["m"], "x").await;
    let (mesh_a, _addr_a) = make_mesh_node("node-a", "http://127.0.0.1:1".to_string()).await;
    let (mesh_b, addr_b) = make_mesh_node("node-b", format!("http://{ollama_b}")).await;

    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    mesh_a.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    assert_eq!(mesh_a.peer_count().await, 1);

    let proxy = serve_node_proxy(Arc::clone(&mesh_a), "node-a").await;
    let client = reqwest::Client::new();

    // Read the peer's fingerprint from status, then remove by it.
    let status: serde_json::Value = client
        .get(format!("http://{proxy}/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let fp = status["peers"][0]["fingerprint"]
        .as_str()
        .unwrap()
        .to_string();

    let resp = client
        .delete(format!("http://{proxy}/v1/peers/{fp}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        mesh_a.peer_count().await,
        0,
        "removed peer must be dropped from the live connection table"
    );

    // Removing an unknown fingerprint is a 404.
    let resp = client
        .delete(format!("http://{proxy}/v1/peers/nonexistent"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

/// #93: `GET`/`POST /v1/trust` view and edit the live policy, and the edit
/// takes effect on the running mesh (hot-reload) without a restart.
#[tokio::test]
async fn test_trust_view_and_edit_hot_reloads() {
    init_crypto();
    let (mesh_a, _addr_a) = make_mesh_node("node-a", "http://127.0.0.1:1".to_string()).await;
    let proxy = serve_node_proxy(Arc::clone(&mesh_a), "node-a").await;
    let client = reqwest::Client::new();

    // Default policy is allow-all.
    let p: serde_json::Value = client
        .get(format!("http://{proxy}/v1/trust"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(p["default_allow"], true);

    // Flip the default to deny.
    let p: serde_json::Value = client
        .post(format!("http://{proxy}/v1/trust"))
        .json(&serde_json::json!({ "action": "set_default", "allow": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(p["default_allow"], false);

    // Add a grant for a peer.
    let peer_hex = "aa".repeat(32);
    let p: serde_json::Value = client
        .post(format!("http://{proxy}/v1/trust"))
        .json(&serde_json::json!({
            "action": "add", "peer": peer_hex, "models": ["llama*"], "rate": 60
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let grants = p["grants"].as_array().unwrap();
    assert!(
        grants
            .iter()
            .any(|g| g["peer"] == peer_hex && g["rate_per_minute"] == 60),
        "the new grant must appear in the returned policy"
    );

    // The change hot-reloaded into the mesh's live policy, no restart.
    assert!(!mesh_a.trust_policy().default_allow);

    // A malformed peer key is a clean 400.
    let resp = client
        .post(format!("http://{proxy}/v1/trust"))
        .json(&serde_json::json!({ "action": "add", "peer": "nothex", "models": ["*"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

/// #106: two spokes of a hub-and-spoke mesh must be able to use each other's
/// models. Routing used to consider only directly connected peers, so B and C
/// were cut off from each other even though the hub reached both.
#[tokio::test]
async fn test_spoke_can_reach_another_spokes_model_through_the_hub() {
    init_crypto();

    let ollama_hub = mock_ollama(vec!["on-hub"], "from-hub").await;
    let ollama_b = mock_ollama(vec!["on-b"], "from-b").await;
    let ollama_c = mock_ollama(vec!["on-c"], "from-c").await;

    let (hub, hub_addr) = make_mesh_node("hub", format!("http://{ollama_hub}")).await;
    let (spoke_b, _) = make_mesh_node("spoke-b", format!("http://{ollama_b}")).await;
    let (spoke_c, _) = make_mesh_node("spoke-c", format!("http://{ollama_c}")).await;

    for (mesh, model) in [(&hub, "on-hub"), (&spoke_b, "on-b"), (&spoke_c, "on-c")] {
        mesh.update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: model.to_string(),
            ..Default::default()
        }])
        .await;
    }

    // Both spokes dial the hub. Neither ever learns of the other directly.
    let invite =
        infermesh_crypto::invite::InviteData::new(hub_addr, hub.identity().public_key_bytes());
    spoke_b.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    spoke_c.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    // The hub re-advertises as the peer set grows, so B should now see C's
    // model as reachable even though it has no connection to C.
    hub.broadcast_capabilities_if_changed().await;
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    assert_eq!(
        spoke_b.peer_count().await,
        1,
        "B is only connected to the hub"
    );

    let proxy_b = serve_node_proxy(Arc::clone(&spoke_b), "spoke-b").await;
    let resp = reqwest::Client::new()
        .post(format!("http://{proxy_b}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "on-c",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        200,
        "a spoke must reach the other spoke's model through the hub"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"].as_str().unwrap(),
        "from-c",
        "and the answer must come from the node that actually serves it"
    );
}

/// #106: a model nothing in the mesh serves must still fail, rather than being
/// forwarded around until the hop budget runs out.
#[tokio::test]
async fn test_unknown_model_still_fails_with_forwarding_enabled() {
    init_crypto();

    let ollama_hub = mock_ollama(vec!["on-hub"], "from-hub").await;
    let ollama_b = mock_ollama(vec!["on-b"], "from-b").await;
    let (hub, hub_addr) = make_mesh_node("hub", format!("http://{ollama_hub}")).await;
    let (spoke_b, _) = make_mesh_node("spoke-b", format!("http://{ollama_b}")).await;

    hub.update_capabilities(vec![infermesh_core::capability::ModelCapability {
        name: "on-hub".to_string(),
        ..Default::default()
    }])
    .await;

    let invite =
        infermesh_crypto::invite::InviteData::new(hub_addr, hub.identity().public_key_bytes());
    spoke_b.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // B's proxy with B's working backend. The backend answers "no such
    // model", so the 404 below is a statement about the whole mesh. With an
    // unreachable backend the node could not say that much, and reports the
    // backend failure instead (see
    // local_backend_failure_is_not_reported_as_model_not_found).
    let proxy_b = serve(AppState {
        backend: Arc::new(OllamaBackend::new(&format!("http://{ollama_b}")).unwrap()),
        mesh: Some(Arc::clone(&spoke_b)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "spoke-b".to_string(),
    })
    .await;
    let resp = reqwest::Client::new()
        .post(format!("http://{proxy_b}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "nobody-has-this",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "an unroutable model must still 404");
}

/// A model reachable only through an intermediate peer was served on request
/// and listed by `/v1/status`, but missing from `/v1/models` (#139). That is
/// the listing OpenAI clients build their model picker from, so the model was
/// usable and invisible.
#[tokio::test]
async fn models_lists_a_model_reachable_only_through_another_peer() {
    init_crypto();

    let ollama_hub = mock_ollama(vec!["on-hub"], "from-hub").await;
    let ollama_b = mock_ollama(vec!["on-b"], "from-b").await;
    let ollama_c = mock_ollama(vec!["on-c"], "from-c").await;

    let (hub, hub_addr) = make_mesh_node("hub", format!("http://{ollama_hub}")).await;
    let (spoke_b, _) = make_mesh_node("spoke-b", format!("http://{ollama_b}")).await;
    let (spoke_c, _) = make_mesh_node("spoke-c", format!("http://{ollama_c}")).await;

    for (mesh, model) in [(&hub, "on-hub"), (&spoke_b, "on-b"), (&spoke_c, "on-c")] {
        mesh.update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: model.to_string(),
            ..Default::default()
        }])
        .await;
    }

    let invite =
        infermesh_crypto::invite::InviteData::new(hub_addr, hub.identity().public_key_bytes());
    spoke_b.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    spoke_c.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    hub.broadcast_capabilities_if_changed().await;
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    // B's proxy with B's real backend, so its own model is in the catalog as
    // local and the test can check it is not also offered as a detour.
    let proxy_b = serve(AppState {
        backend: Arc::new(OllamaBackend::new(&format!("http://{ollama_b}")).unwrap()),
        mesh: Some(Arc::clone(&spoke_b)),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "spoke-b".to_string(),
    })
    .await;

    let body: serde_json::Value = reqwest::get(format!("http://{proxy_b}/v1/models"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let providers = |id: &str| -> Vec<String> {
        body["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("{id} missing from /v1/models: {body}"))["infermesh"]
            ["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap().to_string())
            .collect()
    };

    assert_eq!(
        providers("on-c"),
        ["via:hub"],
        "the far spoke's model is listed, naming the next hop"
    );
    assert_eq!(
        providers("on-hub"),
        ["mesh:hub"],
        "a model the hub serves itself stays a direct provider"
    );
    assert_eq!(
        providers("on-b"),
        ["local"],
        "B's own model must not come back as reachable through the hub"
    );

    // The same in the other direction, and the listing agrees with routing.
    let proxy_c = serve_node_proxy(Arc::clone(&spoke_c), "spoke-c").await;
    let listing = reqwest::get(format!("http://{proxy_c}/v1/models"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(listing.contains("\"on-b\""), "C lists B's model: {listing}");
}

/// `/metrics` labels its counters with configured API-key names, each key's
/// request and 429 totals, connected peer names and routing scores. On a node
/// that requires a key for `/v1/status`, serving that unauthenticated was the
/// one hole in an otherwise consistent perimeter.
#[tokio::test]
async fn metrics_is_behind_the_key_when_the_api_is() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let auth = AuthConfig {
        api_key: None,
        keys: vec![
            key("alice", "sk-alice", None),
            admin_key("scraper", "sk-scraper"),
        ],
    };
    let addr = auth_server(&format!("http://{ollama}"), auth).await;
    let client = reqwest::Client::new();
    let metrics = format!("http://{addr}/metrics");

    let r = client.get(&metrics).send().await.unwrap();
    assert_eq!(
        r.status(),
        401,
        "an authenticated node must not disclose key names to an anonymous caller"
    );

    // Nor to a caller who only holds an inference key: the endpoint names
    // every other key and every peer.
    let r = client
        .get(&metrics)
        .bearer_auth("sk-alice")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "an inference key must not scrape");
    assert!(
        !r.text().await.unwrap().contains("infermesh_"),
        "the refusal must not carry any metrics"
    );

    let r = client
        .get(&metrics)
        .bearer_auth("sk-scraper")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "an admin key still scrapes");
    assert!(
        r.text().await.unwrap().contains("infermesh_"),
        "the authenticated scrape returns real metrics, not an empty body"
    );

    // /health stays open: it carries nothing and is what a load balancer polls.
    assert_eq!(
        client
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap()
            .status(),
        200,
        "protecting /metrics must not drag /health behind a key"
    );
}

/// Scraping over a trusted network is a normal deployment, so the operator can
/// opt back out. What they could not do before is choose at all.
#[tokio::test]
async fn metrics_can_be_left_open_on_an_authenticated_node() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let auth = AuthConfig {
        api_key: None,
        keys: vec![key("alice", "sk-alice", None)],
    };
    let addr = auth_server_with_metrics(
        &format!("http://{ollama}"),
        auth,
        MetricsConfig {
            require_auth: Some(false),
        },
    )
    .await;
    let client = reqwest::Client::new();

    assert_eq!(
        client
            .get(format!("http://{addr}/metrics"))
            .send()
            .await
            .unwrap()
            .status(),
        200,
        "an explicit opt-out must keep an existing scraper working"
    );
    assert_eq!(
        client
            .get(format!("http://{addr}/v1/models"))
            .send()
            .await
            .unwrap()
            .status(),
        401,
        "opting metrics out must not open the rest of the API"
    );
}

/// An unauthenticated node is unchanged: nothing on it requires a key, so
/// `/metrics` is not the odd one out and scrapers keep working.
#[tokio::test]
async fn metrics_stays_open_when_nothing_else_is_protected() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let addr = auth_server(&format!("http://{ollama}"), AuthConfig::default()).await;
    assert_eq!(
        reqwest::get(format!("http://{addr}/metrics"))
            .await
            .unwrap()
            .status(),
        200,
    );
}

/// Every management route, as (method, path, body). These decide who is in
/// the mesh and what they may use, so an inference key must be refused on
/// each one. A new management route belongs in this list.
fn management_routes() -> Vec<(reqwest::Method, &'static str, serde_json::Value)> {
    use reqwest::Method;
    use serde_json::json;
    vec![
        (Method::POST, "/v1/invite", json!({})),
        (Method::POST, "/v1/peers", json!({ "invite": "mesh3-x" })),
        (Method::DELETE, "/v1/peers/abc", json!(null)),
        (Method::GET, "/v1/trust", json!(null)),
        (
            Method::POST,
            "/v1/trust",
            json!({ "action": "set_default", "allow": true }),
        ),
        (
            Method::POST,
            "/v1/models/pull",
            json!({ "model": "m1", "anywhere": true }),
        ),
    ]
}

async fn call(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: &str,
    (method, path, body): (reqwest::Method, &str, serde_json::Value),
) -> reqwest::Response {
    let mut req = client
        .request(method, format!("http://{addr}{path}"))
        .bearer_auth(token);
    if !body.is_null() {
        req = req.json(&body);
    }
    req.send().await.unwrap()
}

/// A key issued for inference could mint invites, add and remove peers and
/// rewrite the trust policy, because the auth layer only asked whether the
/// key was configured (#145). Each management route now needs the admin
/// scope, and says so with 403 rather than 401.
#[tokio::test]
async fn inference_key_is_refused_on_every_management_route() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let auth = AuthConfig {
        api_key: None,
        keys: vec![key("alice", "sk-alice", None)],
    };
    let addr = auth_server(&format!("http://{ollama}"), auth).await;
    let client = reqwest::Client::new();

    for route in management_routes() {
        let label = format!("{} {}", route.0, route.1);
        let r = call(&client, addr, "sk-alice", route).await;
        assert_eq!(r.status(), 403, "{label} must refuse an inference key");
        let body: serde_json::Value = r.json().await.unwrap();
        assert_eq!(
            body["error"]["code"], "insufficient_scope",
            "{label} must say the key is valid but lacks the scope: {body}"
        );
    }

    // The same key keeps everything it was issued for.
    let r = client
        .get(format!("http://{addr}/v1/models"))
        .bearer_auth("sk-alice")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "an inference key still lists models");
    let r = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .bearer_auth("sk-alice")
        .json(&serde_json::json!({
            "model": "m1",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "an inference key still runs completions");
}

/// The scope check must not lock out the keys that are meant to administer
/// the node: a named key with `scope = "admin"`, and the legacy single
/// `api_key`, which predates scopes and is how a one-key node is run.
#[tokio::test]
async fn admin_and_legacy_keys_pass_the_scope_check() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let auth = AuthConfig {
        api_key: Some("legacy-secret".to_string()),
        keys: vec![admin_key("ops", "sk-ops")],
    };
    let addr = auth_server(&format!("http://{ollama}"), auth).await;
    let client = reqwest::Client::new();

    for token in ["sk-ops", "legacy-secret"] {
        for route in management_routes() {
            let label = format!("{} {} as {token}", route.0, route.1);
            let status = call(&client, addr, token, route).await.status();
            // This server has no mesh, so the handlers answer with their own
            // errors. What matters is that the request reached one.
            assert_ne!(status, 403, "{label} must not be refused for scope");
            assert_ne!(status, 401, "{label} must authenticate");
        }
    }
}

/// A wrong or missing token on a management route is still 401. The scope
/// check must not turn "who are you" into "you may not", or leak that a route
/// is admin-only to a caller with no key at all.
#[tokio::test]
async fn management_routes_still_answer_401_without_a_valid_key() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let auth = AuthConfig {
        api_key: None,
        keys: vec![admin_key("ops", "sk-ops")],
    };
    let addr = auth_server(&format!("http://{ollama}"), auth).await;
    let client = reqwest::Client::new();

    for route in management_routes() {
        let label = format!("{} {}", route.0, route.1);
        let r = call(&client, addr, "not-a-key", route).await;
        assert_eq!(r.status(), 401, "{label} with a wrong key");
    }
}

/// A node with no keys configured is unchanged: there is no scope to lack.
#[tokio::test]
async fn unauthenticated_node_keeps_management_routes_open() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let addr = serve(no_mesh_state(&format!("http://{ollama}"))).await;
    let client = reqwest::Client::new();

    for (method, path, body) in management_routes() {
        let mut req = client.request(method.clone(), format!("http://{addr}{path}"));
        if !body.is_null() {
            req = req.json(&body);
        }
        let status = req.send().await.unwrap().status();
        assert_ne!(status, 403, "{method} {path} on a node with no keys");
        assert_ne!(status, 401, "{method} {path} on a node with no keys");
    }

    let body: serde_json::Value = client
        .get(format!("http://{addr}/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["scope"], "admin");
}

/// `/v1/status` is how a client learns which models exist, so an inference
/// key needs it. It is also the fullest description of the mesh the API
/// offers. An inference key gets the first without the second.
#[tokio::test]
async fn inference_key_gets_a_reduced_status_with_no_topology() {
    init_crypto();

    let ollama_a = mock_ollama(vec!["only-on-a"], "from-a").await;
    let ollama_b = mock_ollama(vec!["only-on-b"], "from-b").await;
    let (mesh_a, _addr_a) = make_mesh_node("node-a", format!("http://{ollama_a}")).await;
    let (mesh_b, addr_b) = make_mesh_node("secret-peer-b", format!("http://{ollama_b}")).await;
    mesh_b
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "only-on-b".to_string(),
            ..Default::default()
        }])
        .await;
    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    mesh_a.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let auth = AuthConfig {
        api_key: None,
        keys: vec![
            key("alice", "sk-alice", Some(1000)),
            admin_key("ops", "sk-ops"),
        ],
    };
    let addr = serve(AppState {
        backend: Arc::new(OllamaBackend::new(&format!("http://{ollama_a}")).unwrap()),
        mesh: Some(Arc::clone(&mesh_a)),
        auth: Arc::new(AuthState::from_config(&auth)),
        node_name: "node-a".to_string(),
    })
    .await;
    let client = reqwest::Client::new();
    let chat = |token: &'static str| {
        client
            .post(format!("http://{addr}/v1/chat/completions"))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "model": "only-on-b",
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .send()
    };
    // Put a routing decision in the log so there is something to withhold.
    assert_eq!(chat("sk-alice").await.unwrap().status(), 200);

    let status = |token: &'static str| {
        client
            .get(format!("http://{addr}/v1/status"))
            .bearer_auth(token)
            .send()
    };

    // The admin view, to prove the withheld data exists on this node.
    let full: serde_json::Value = status("sk-ops").await.unwrap().json().await.unwrap();
    assert_eq!(full["scope"], "admin");
    assert_eq!(full["peers"][0]["node_name"], "secret-peer-b");
    assert_eq!(full["mesh_models"][0]["peer"], "secret-peer-b");
    assert!(!full["recent_routes"].as_array().unwrap().is_empty());
    assert!(!full["auth_keys"].as_array().unwrap().is_empty());

    let r = status("sk-alice").await.unwrap();
    assert_eq!(r.status(), 200, "an inference key may read status");
    let text = r.text().await.unwrap();
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();

    // Exactly these fields. An allowlist, so a field added to the full status
    // later fails here instead of quietly reaching inference keys.
    let mut fields: Vec<&str> = body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "local_models",
            "mesh_active",
            "mesh_models",
            "node_name",
            "scope"
        ]
    );
    assert!(
        !text.contains("neighbors"),
        "nodes past a peer are topology: {text}"
    );
    assert_eq!(body["scope"], "inference");
    assert_eq!(body["node_name"], "node-a");
    assert_eq!(body["mesh_active"], true);
    assert_eq!(body["local_models"], serde_json::json!(["only-on-a"]));
    assert_eq!(
        body["mesh_models"],
        serde_json::json!([{ "model": "only-on-b" }]),
        "a mesh model is named without the peer that serves it"
    );

    // /v1/models is the other place a peer's name used to appear, as the
    // `mesh:<node>` provider. An inference key is told the model is on the
    // mesh and no more; an admin key still sees which node.
    let models = |token: &'static str| {
        client
            .get(format!("http://{addr}/v1/models"))
            .bearer_auth(token)
            .send()
    };
    let listing = models("sk-alice").await.unwrap().text().await.unwrap();
    assert!(
        !listing.contains("secret-peer-b"),
        "/v1/models must not name the peer to an inference key: {listing}"
    );
    let listed: serde_json::Value = serde_json::from_str(&listing).unwrap();
    let remote = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "only-on-b")
        .expect("the mesh model is still listed");
    assert_eq!(
        remote["infermesh"]["providers"],
        serde_json::json!(["mesh"])
    );
    assert_eq!(remote["owned_by"], "mesh");
    let admin_listing = models("sk-ops").await.unwrap().text().await.unwrap();
    assert!(
        admin_listing.contains("mesh:secret-peer-b"),
        "an admin key still sees the serving node: {admin_listing}"
    );

    // And nothing identifying the peer or the other keys anywhere in the
    // body, whatever field it might have been nested under.
    let peer_fingerprint = full["peers"][0]["fingerprint"].as_str().unwrap();
    for secret in [
        "secret-peer-b",
        peer_fingerprint,
        &addr_b.to_string(),
        "ops",
        "rate_per_minute",
    ] {
        assert!(
            !text.contains(secret),
            "reduced status must not contain {secret:?}: {text}"
        );
    }
}

/// A local backend that has the model and fails to run it was reported as
/// 404 `model_not_found` whenever no peer could take the request, because the
/// empty mesh result replaced the local error (#140). The caller was told to
/// go and find a model the node lists as its own.
#[tokio::test]
async fn local_backend_failure_is_not_reported_as_model_not_found() {
    init_crypto();

    // The backend lists the model and answers every inference call with 500.
    let ollama = broken_ollama(vec!["present"]).await;
    let url = format!("http://{ollama}");
    // A mesh with no peers: the fallback runs and finds nobody to ask.
    let (mesh, _addr) = make_mesh_node("node-a", url.clone()).await;
    let addr = serve(AppState {
        backend: Arc::new(OllamaBackend::new(&url).unwrap()),
        mesh: Some(mesh),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-a".to_string(),
    })
    .await;
    let client = reqwest::Client::new();

    let chat = |stream: bool| {
        serde_json::json!({
            "model": "present",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": stream,
        })
    };
    let completion =
        |stream: bool| serde_json::json!({ "model": "present", "prompt": "hi", "stream": stream });
    let cases = [
        ("/v1/chat/completions", chat(false)),
        ("/v1/chat/completions", chat(true)),
        ("/v1/completions", completion(false)),
        ("/v1/completions", completion(true)),
        (
            "/v1/embeddings",
            serde_json::json!({ "model": "present", "input": "hi" }),
        ),
    ];
    for (path, body) in cases {
        let label = format!("{path} {body}");
        let r = client
            .post(format!("http://{addr}{path}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 502, "{label}: a backend failure is a 502");
        let err: serde_json::Value = r.json().await.unwrap();
        assert_ne!(
            err["error"]["type"], "model_not_found",
            "{label}: the model exists, it failed to run: {err}"
        );
        assert!(
            err["error"]["message"]
                .as_str()
                .unwrap()
                .contains("ollama crashed"),
            "{label}: the backend's own error must reach the caller: {err}"
        );
    }

    // A model the backend does not have, with nobody on the mesh to ask, is
    // still what model_not_found is for.
    let missing = mock_ollama(vec!["other"], "x").await;
    let url = format!("http://{missing}");
    let (mesh, _addr) = make_mesh_node("node-b", url.clone()).await;
    let addr = serve(AppState {
        backend: Arc::new(OllamaBackend::new(&url).unwrap()),
        mesh: Some(mesh),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-b".to_string(),
    })
    .await;
    let r = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "absent",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let err: serde_json::Value = r.json().await.unwrap();
    assert_eq!(err["error"]["type"], "model_not_found");

    // A backend that cannot be reached at all cannot vouch that a model is
    // absent, so the node reports the backend failure, and that the mesh was
    // no help, instead of claiming the model does not exist.
    let (mesh, _addr) = make_mesh_node("node-c", "http://127.0.0.1:1".to_string()).await;
    let addr = serve(AppState {
        backend: Arc::new(OllamaBackend::new("http://127.0.0.1:1").unwrap()),
        mesh: Some(mesh),
        auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
        node_name: "node-c".to_string(),
    })
    .await;
    let r = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "anything",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 502);
    let err: serde_json::Value = r.json().await.unwrap();
    assert!(
        err["error"]["message"]
            .as_str()
            .unwrap()
            .ends_with("no mesh peer serves this model either"),
        "{err}"
    );
}

/// The sampling checks apply to `/v1/completions` exactly as to chat, and a
/// refused request never reaches a backend (#115).
#[tokio::test]
async fn invalid_sampling_is_refused_on_completions_before_any_backend_call() {
    init_crypto();
    // A working backend: if validation let the request through it would be
    // served with 200, so a 400 here can only have come from validation.
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let addr = serve(no_mesh_state(&format!("http://{ollama}"))).await;
    let client = reqwest::Client::new();

    for (field, value) in [
        ("frequency_penalty", serde_json::json!(99)),
        ("presence_penalty", serde_json::json!(-50)),
        ("max_tokens", serde_json::json!(0)),
        ("temperature", serde_json::json!(9)),
    ] {
        for stream in [false, true] {
            let mut body = serde_json::json!({"model": "m1", "prompt": "hi", "stream": stream});
            body[field] = value.clone();
            let r = client
                .post(format!("http://{addr}/v1/completions"))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 400, "{field}={value} stream={stream}");
        }
    }

    // `max_completion_tokens` is the newer name for the same limit and is
    // held to the same rule; it used to be dropped as an unknown field.
    let r = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "m1",
            "messages": [{"role": "user", "content": "hi"}],
            "max_completion_tokens": 0
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400, "max_completion_tokens: 0");

    // The boundaries are valid and are served.
    let r = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "m1",
            "messages": [{"role": "user", "content": "hi"}],
            "frequency_penalty": 2, "presence_penalty": -2, "max_completion_tokens": 1
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "in-range values must be served");
}

/// `/v1/embeddings` forwarded `""` and `null`, returning a vector for nothing
/// (#123). Chat and completions already refused the equivalents.
#[tokio::test]
async fn embeddings_refuses_empty_and_null_input() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let addr = serve(no_mesh_state(&format!("http://{ollama}"))).await;
    let client = reqwest::Client::new();

    for input in [
        serde_json::json!(""),
        serde_json::json!(null),
        serde_json::json!([]),
        serde_json::json!(["a", ""]),
    ] {
        let r = client
            .post(format!("http://{addr}/v1/embeddings"))
            .json(&serde_json::json!({"model": "m1", "input": input}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "input={input}");
        let body: serde_json::Value = r.json().await.unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error", "{body}");
    }
}

/// A body over the limit was refused with 400 while the threat model
/// documented 413 (#123). 413 is what a client branches on.
#[tokio::test]
async fn oversize_body_is_413() {
    init_crypto();
    let addr = serve(no_mesh_state("http://127.0.0.1:1")).await;
    let client = reqwest::Client::new();
    let prompt = "a".repeat(33 * 1024 * 1024);

    for path in ["/v1/completions", "/v1/chat/completions", "/v1/embeddings"] {
        let r = client
            .post(format!("http://{addr}{path}"))
            .json(&serde_json::json!({"model": "m1", "prompt": prompt, "input": "x"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 413, "{path}");
        let body: serde_json::Value = r.json().await.unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error", "{path}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("32 MiB"),
            "{path}: {body}"
        );
    }

    // Malformed JSON is still a 400, not swept into the new status.
    let r = client
        .post(format!("http://{addr}/v1/completions"))
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
}

/// RFC 9110 makes the authentication scheme case-insensitive. `bearer` was
/// answered 401 "Invalid or missing API key" with a valid key (#151).
#[tokio::test]
async fn bearer_scheme_is_case_insensitive() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let auth = AuthConfig {
        api_key: Some("s3cret".to_string()),
        keys: vec![],
    };
    let addr = auth_server(&format!("http://{ollama}"), auth).await;
    let client = reqwest::Client::new();
    let models = format!("http://{addr}/v1/models");

    for header in ["Bearer s3cret", "bearer s3cret", "BEARER s3cret"] {
        let r = client
            .get(&models)
            .header("authorization", header)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{header:?}");
    }
    // A different scheme, or the right scheme with the wrong key, is still
    // refused.
    for header in ["Basic s3cret", "bearer wrong", "s3cret"] {
        let r = client
            .get(&models)
            .header("authorization", header)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401, "{header:?}");
    }
}

/// A 429 from the per-key limiter says when to come back (#151).
#[tokio::test]
async fn per_key_429_carries_retry_after() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let auth = AuthConfig {
        api_key: None,
        // 2 per minute: one token every 30 seconds.
        keys: vec![key("capped", "sk-capped", Some(2))],
    };
    let addr = auth_server(&format!("http://{ollama}"), auth).await;
    let client = reqwest::Client::new();
    let models = format!("http://{addr}/v1/models");

    for _ in 0..2 {
        let r = client
            .get(&models)
            .bearer_auth("sk-capped")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert!(
            r.headers().get("retry-after").is_none(),
            "an admitted request has nothing to wait for"
        );
    }
    let r = client
        .get(&models)
        .bearer_auth("sk-capped")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 429);
    let secs: u64 = r
        .headers()
        .get("retry-after")
        .expect("a 429 must carry Retry-After")
        .to_str()
        .unwrap()
        .parse()
        .expect("Retry-After must be whole seconds");
    assert!((1..=30).contains(&secs), "Retry-After: {secs}");
}

/// `GET /v1/models/{id}` is part of the OpenAI models API and was a bare 404
/// (#151).
#[tokio::test]
async fn a_single_model_can_be_retrieved() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1", "hf.co/org/name:q4"], "hi").await;
    let addr = serve(no_mesh_state(&format!("http://{ollama}"))).await;
    let client = reqwest::Client::new();

    let listed: serde_json::Value = client
        .get(format!("http://{addr}/v1/models"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // Ids with a colon and with slashes both resolve.
    for id in ["m1", "hf.co/org/name:q4"] {
        let r = client
            .get(format!("http://{addr}/v1/models/{id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{id}");
        let model: serde_json::Value = r.json().await.unwrap();
        assert_eq!(model["id"], id);
        assert_eq!(model["object"], "model");
        let from_list = listed["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .unwrap();
        assert_eq!(&model, from_list, "retrieve and list must agree on {id}");
    }

    let r = client
        .get(format!("http://{addr}/v1/models/nope"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let err: serde_json::Value = r.json().await.unwrap();
    assert_eq!(err["error"]["type"], "model_not_found", "{err}");

    // The pull route keeps its path: a GET there is a wrong method, not a
    // lookup of a model called "pull".
    let r = client
        .get(format!("http://{addr}/v1/models/pull"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 405);
}

/// Retrieval sits behind the same key as the listing.
#[tokio::test]
async fn retrieving_a_model_requires_the_api_key() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let auth = AuthConfig {
        api_key: None,
        keys: vec![key("alice", "sk-alice", None)],
    };
    let addr = auth_server(&format!("http://{ollama}"), auth).await;
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/v1/models/m1");

    assert_eq!(client.get(&url).send().await.unwrap().status(), 401);
    let r = client
        .get(&url)
        .bearer_auth("sk-alice")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "an inference key may retrieve a model");
}

/// An unmatched path answered 404 with an empty body, which an SDK reports as
/// a JSON decode failure instead of a not-found (#151).
#[tokio::test]
async fn unknown_routes_return_the_error_envelope() {
    init_crypto();
    let addr = serve(no_mesh_state("http://127.0.0.1:1")).await;
    let client = reqwest::Client::new();

    let r = client
        .get(format!("http://{addr}/v1/nope"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let err: serde_json::Value = r.json().await.expect("a JSON body, not an empty one");
    assert_eq!(err["error"]["type"], "invalid_request_error");
    assert_eq!(err["error"]["code"], "unknown_route");
    assert!(
        err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("GET /v1/nope"),
        "{err}"
    );

    // The Responses API is what a current OpenAI SDK reaches for first.
    let r = client
        .post(format!("http://{addr}/v1/responses"))
        .json(&serde_json::json!({"model": "m1", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let err: serde_json::Value = r.json().await.unwrap();
    assert!(
        err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("/v1/chat/completions"),
        "the message should say what to use instead: {err}"
    );

    // Known routes are untouched by the fallback.
    assert_eq!(
        client
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}

/// Request metrics were labelled with the raw request path, so every distinct
/// URL anyone asked for became a permanent counter and histogram. That is
/// unbounded memory from unauthenticated requests. The label is now the
/// matched route, and everything unmatched shares one.
#[tokio::test]
async fn request_metrics_are_labelled_by_route_not_by_url() {
    init_crypto();
    let ollama = mock_ollama(vec!["m1"], "hi").await;
    let addr = serve(no_mesh_state(&format!("http://{ollama}"))).await;
    let client = reqwest::Client::new();

    // Unique per test run: the Prometheus registry is shared by every test in
    // this binary, so the assertions below look for these strings only.
    let tag = uuid_like();
    for i in 0..25 {
        for url in [
            format!("http://{addr}/probe-{tag}-{i}"),
            format!("http://{addr}/v1/models/model-{tag}-{i}"),
        ] {
            client.get(url).send().await.unwrap();
        }
    }

    let metrics = client
        .get(format!("http://{addr}/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        !metrics.contains(&tag),
        "a caller-chosen path must never become a label value"
    );
    assert!(
        metrics.contains("path=\"unmatched\""),
        "unmatched requests are counted under one shared label"
    );
    assert!(
        metrics.contains("path=\"/v1/models/{*id}\""),
        "a parameterized route is counted under its template"
    );
}

/// Distinct enough to tell this run's requests apart in the shared registry.
fn uuid_like() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{nanos:x}-{}", std::process::id())
}

/// A grant stores a 64-hex key, and nothing else in the API identifies a peer
/// that way. `GET /v1/trust` now also says which peer each key is (#152).
#[tokio::test]
async fn trust_view_identifies_each_granted_peer() {
    init_crypto();
    let ollama_b = mock_ollama(vec!["m1"], "hi").await;
    let (mesh_a, _addr_a) = make_mesh_node("node-a", "http://127.0.0.1:1".to_string()).await;
    let (mesh_b, addr_b) = make_mesh_node("node-b", format!("http://{ollama_b}")).await;
    let invite =
        infermesh_crypto::invite::InviteData::new(addr_b, mesh_b.identity().public_key_bytes());
    mesh_a.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let proxy = serve_node_proxy(Arc::clone(&mesh_a), "node-a").await;
    let client = reqwest::Client::new();
    let b_hex = infermesh_core::trust::hex_encode_32(&mesh_b.identity().public_key_bytes());
    let stranger_hex = "ab".repeat(32);

    for peer in [&b_hex, &stranger_hex] {
        let r = client
            .post(format!("http://{proxy}/v1/trust"))
            .json(&serde_json::json!({ "action": "add", "peer": peer, "models": ["*"] }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
    }

    let view: serde_json::Value = client
        .get(format!("http://{proxy}/v1/trust"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // The policy itself is still at the top level, as before.
    assert_eq!(view["grants"].as_array().unwrap().len(), 2);
    let who = |hex: &str| {
        view["peers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["peer"] == hex)
            .unwrap_or_else(|| panic!("no identity for {hex}: {view}"))
            .clone()
    };
    // A connected peer is named, with the fingerprint status shows for it.
    let b = who(&b_hex);
    assert_eq!(b["fingerprint"], mesh_b.identity().fingerprint());
    assert_eq!(b["node_name"], "node-b");
    // A key granted ahead of any connection still has a fingerprint.
    let stranger = who(&stranger_hex);
    assert!(stranger["fingerprint"].is_string());
    assert!(stranger.get("node_name").is_none(), "{stranger}");

    // An expiry too large to represent is refused instead of wrapping into
    // the past.
    let r = client
        .post(format!("http://{proxy}/v1/trust"))
        .json(&serde_json::json!({
            "action": "add", "peer": b_hex, "models": ["*"], "expires_hours": u64::MAX
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
}

/// B's `/v1/models` view of what node A offers, by model id.
async fn models_from(client: &reqwest::Client, proxy: SocketAddr, provider: &str) -> Vec<String> {
    let body: serde_json::Value = client
        .get(format!("http://{proxy}/v1/models"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // With nothing local and nothing on the mesh the listing is a 503 with
    // no `data`, which for this purpose is an empty list.
    let mut ids: Vec<String> = body["data"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|m| {
            m["infermesh"]["providers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p == provider)
        })
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

/// The trust policy was enforced only when a request arrived. A peer with no
/// grant was still sent the whole catalogue, listed it as available, and
/// routed requests that could only be refused (#146). A node now tells a peer
/// only about the models that peer may use, and updates that when the policy
/// changes.
#[tokio::test]
async fn denied_peer_is_not_told_what_it_may_not_use() {
    init_crypto();
    let ollama_a = mock_ollama(vec!["alpha", "llama-small", "llama-big"], "from-a").await;
    let backend_a: Arc<dyn infermesh_core::backend::Backend> =
        Arc::new(OllamaBackend::new(&format!("http://{ollama_a}")).unwrap());
    // A denies every peer it has no grant for, from the start.
    let (mesh_a, addr_a) = make_mesh_node_with_backend_and_trust(
        "node-a",
        backend_a,
        Some(Arc::new(infermesh_core::trust::TrustPolicy::deny_all())),
    )
    .await;
    mesh_a
        .update_capabilities(
            ["alpha", "llama-small", "llama-big"]
                .into_iter()
                .map(|name| infermesh_core::capability::ModelCapability {
                    name: name.to_string(),
                    ..Default::default()
                })
                .collect(),
        )
        .await;

    let (mesh_b, _addr_b) = make_mesh_node("node-b", "http://127.0.0.1:1".to_string()).await;
    let b_hex = infermesh_core::trust::hex_encode_32(&mesh_b.identity().public_key_bytes());
    let invite =
        infermesh_crypto::invite::InviteData::new(addr_a, mesh_a.identity().public_key_bytes());
    mesh_b.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    let proxy_b = serve_node_proxy(Arc::clone(&mesh_b), "node-b").await;
    let proxy_a = serve_node_proxy(Arc::clone(&mesh_a), "node-a").await;
    let client = reqwest::Client::new();
    let seen = || models_from(&client, proxy_b, "mesh:node-a");

    // Denied outright: B is connected to A and is told nothing about it,
    // including on first contact.
    assert_eq!(mesh_b.peer_count().await, 1);
    assert!(seen().await.is_empty(), "a denied peer must see no models");
    let status: serde_json::Value = client
        .get(format!("http://{proxy_b}/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["peers"][0]["model_count"], 0);
    assert_eq!(status["peers"][0]["loaded_models"], serde_json::json!([]));
    // And so B does not send A a request that could only be refused.
    let r = client
        .post(format!("http://{proxy_b}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "alpha", "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_ne!(r.status(), 403, "B should not have asked A at all");

    // A grant for a pattern, made through A's API while both are running.
    // B is told about the matching models and no others, with no reconnect.
    let edit = |body: serde_json::Value| {
        client
            .post(format!("http://{proxy_a}/v1/trust"))
            .json(&body)
            .send()
    };
    let r = edit(serde_json::json!({
        "action": "add", "peer": b_hex, "models": ["llama*"]
    }))
    .await
    .unwrap();
    assert_eq!(r.status(), 200);
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(seen().await, ["llama-big", "llama-small"]);

    // What B is told matches what B can do.
    let r = client
        .post(format!("http://{proxy_b}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "llama-small", "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "a granted model is served");

    // Revoked again: the models disappear from B's view.
    let r = edit(serde_json::json!({ "action": "revoke", "peer": b_hex }))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(seen().await.is_empty(), "a revoked peer must see no models");

    // Removed: the deny-all entry is gone, not rewritten. With the default
    // still deny, B stays shut out, but by the default and not by an entry.
    let r = edit(serde_json::json!({ "action": "remove", "peer": b_hex }))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let view: serde_json::Value = r.json().await.unwrap();
    assert_eq!(
        view["grants"],
        serde_json::json!([]),
        "the entry is deleted"
    );
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(seen().await.is_empty());

    // Opening the default now reaches B, which it could not while the
    // deny-all entry stood: that is the difference between remove and revoke.
    let r = edit(serde_json::json!({ "action": "set_default", "allow": true }))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(
        !seen().await.is_empty(),
        "with no entry left, B follows the default"
    );

    // Removing a peer that has no entry is reported, not accepted.
    let r = edit(serde_json::json!({ "action": "remove", "peer": b_hex }))
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    // And a malformed key is a bad request, as for the other actions.
    let r = edit(serde_json::json!({ "action": "remove", "peer": "nothex" }))
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
}

/// A backend that, like Ollama, serves `mistral` as `mistral:latest` and says
/// so in every response and every stream chunk.
async fn mock_ollama_resolving_tags() -> SocketAddr {
    fn resolved(body: &serde_json::Value) -> String {
        let name = body.get("model").and_then(|m| m.as_str()).unwrap_or("");
        if name.contains(':') {
            name.to_string()
        } else {
            format!("{name}:latest")
        }
    }
    fn reply(body: &serde_json::Value, parts: [serde_json::Value; 2]) -> axum::response::Response {
        use axum::response::IntoResponse;
        if body
            .get("stream")
            .and_then(|s| s.as_bool())
            .unwrap_or(false)
        {
            // NDJSON: one content chunk, then the terminating one.
            format!("{}\n{}\n", parts[0], parts[1]).into_response()
        } else {
            axum::Json(parts[1].clone()).into_response()
        }
    }
    let app = Router::new()
        .route(
            "/api/tags",
            get(|| async {
                axum::Json(serde_json::json!({"models": [{"name": "mistral:latest"}]}))
            }),
        )
        .route(
            "/api/chat",
            post(|body: axum::Json<serde_json::Value>| async move {
                let model = resolved(&body);
                reply(
                    &body,
                    [
                        serde_json::json!({
                            "model": model,
                            "message": {"role": "assistant", "content": "hi"},
                            "done": false,
                        }),
                        serde_json::json!({
                            "model": model,
                            "message": {"role": "assistant", "content": "hi"},
                            "done": true, "done_reason": "stop",
                            "prompt_eval_count": 1, "eval_count": 1,
                        }),
                    ],
                )
            }),
        )
        .route(
            "/api/generate",
            post(|body: axum::Json<serde_json::Value>| async move {
                let model = resolved(&body);
                reply(
                    &body,
                    [
                        serde_json::json!({"model": model, "response": "hi", "done": false}),
                        serde_json::json!({
                            "model": model, "response": "hi",
                            "done": true, "done_reason": "stop",
                            "prompt_eval_count": 1, "eval_count": 1,
                        }),
                    ],
                )
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// Every `model` value in a response body: the one field of a JSON response,
/// or one per `data:` chunk of an SSE stream.
fn reported_models(body: &str) -> Vec<String> {
    let chunks: Vec<serde_json::Value> = if body.trim_start().starts_with('{') {
        vec![serde_json::from_str(body).unwrap()]
    } else {
        body.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .filter(|d| *d != "[DONE]")
            .map(|d| serde_json::from_str(d).unwrap())
            .collect()
    };
    chunks
        .iter()
        .map(|c| {
            c["model"]
                .as_str()
                .expect("chunk names a model")
                .to_string()
        })
        .collect()
}

/// One model has one name, however it was asked for and whichever path
/// served it. A request may omit the tag; the response used to report the
/// resolved name when not streaming and echo the requested one when
/// streaming, and the routing log filed the two spellings as two models.
#[tokio::test]
async fn a_model_is_reported_under_one_name_on_every_path() {
    init_crypto();
    let ollama = mock_ollama_resolving_tags().await;

    // Node A serves the model; node B has no backend and reaches it over the
    // mesh. A local proxy in front of the same backend covers the local path.
    let (mesh_a, addr_a) = make_mesh_node("node-a", format!("http://{ollama}")).await;
    mesh_a
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "mistral:latest".to_string(),
            ..Default::default()
        }])
        .await;
    let (mesh_b, _addr_b) = make_mesh_node("node-b", "http://127.0.0.1:1".to_string()).await;
    let invite =
        infermesh_crypto::invite::InviteData::new(addr_a, mesh_a.identity().public_key_bytes());
    mesh_b.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let relayed = serve_node_proxy(Arc::clone(&mesh_b), "node-b").await;

    let local_app = create_router_with_config(
        AppState {
            backend: Arc::new(OllamaBackend::new(&format!("http://{ollama}")).unwrap()),
            mesh: None,
            auth: Arc::new(AuthState::from_config(&AuthConfig::default())),
            node_name: "local".to_string(),
        },
        RouterConfig {
            allowed_origins: vec![],
            ..Default::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, local_app).await.unwrap();
    });

    let client = reqwest::Client::new();
    for (path_name, proxy) in [("local", local), ("relayed", relayed)] {
        for requested in ["mistral", "mistral:latest"] {
            for stream in [false, true] {
                for (endpoint, body) in [
                    (
                        "chat/completions",
                        serde_json::json!({
                            "model": requested, "stream": stream,
                            "messages": [{"role": "user", "content": "hi"}]
                        }),
                    ),
                    (
                        "completions",
                        serde_json::json!({"model": requested, "stream": stream, "prompt": "hi"}),
                    ),
                ] {
                    let what = format!("{path_name} {endpoint} model={requested} stream={stream}");
                    let r = client
                        .post(format!("http://{proxy}/v1/{endpoint}"))
                        .json(&body)
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(r.status(), 200, "{what}");
                    let models = reported_models(&r.text().await.unwrap());
                    assert!(!models.is_empty(), "{what}: no chunks");
                    for model in models {
                        assert_eq!(model, "mistral:latest", "{what}");
                    }
                }
            }
        }
    }

    // The routing log files every one of B's requests under the one name.
    let status: serde_json::Value = client
        .get(format!("http://{relayed}/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let routes = status["recent_routes"].as_array().unwrap();
    assert_eq!(routes.len(), 8, "two spellings, two modes, two endpoints");
    for route in routes {
        assert_eq!(route["model"], "mistral:latest", "{route}");
    }
}

// ── Multi-hop model pull (#154) ──────────────────────────────────────────────

/// A mock Ollama whose `/api/pull` counts how many pulls it was asked to run,
/// so a test can tell which machine a pull actually landed on.
async fn mock_ollama_counting_pulls() -> (SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    let app = Router::new().route(
        "/api/pull",
        post(move |_body: axum::Json<serde_json::Value>| {
            let seen = Arc::clone(&seen);
            async move {
                use axum::response::IntoResponse;
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (
                    [(axum::http::header::CONTENT_TYPE, "application/x-ndjson")],
                    "{\"status\":\"pulling manifest\"}\n{\"status\":\"success\"}\n",
                )
                    .into_response()
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, count)
}

/// An open-by-default policy with one grant per `(node, models, allow_pull)`.
/// Open by default on purpose: every refusal below has to come from the pull
/// permission, not from the node being shut out altogether.
fn pull_policy_for(
    grants: &[(&Arc<infermesh_net::mesh::Mesh>, &[&str], bool)],
) -> Arc<infermesh_core::trust::TrustPolicy> {
    Arc::new(infermesh_core::trust::TrustPolicy {
        default_allow: true,
        grants: grants
            .iter()
            .map(
                |(mesh, models, allow_pull)| infermesh_core::trust::TrustGrant {
                    peer: infermesh_core::trust::hex_encode_32(&mesh.identity().public_key_bytes()),
                    models: models.iter().map(|m| m.to_string()).collect(),
                    rate_per_minute: None,
                    expires_at: None,
                    note: None,
                    allow_pull: *allow_pull,
                },
            )
            .collect(),
    })
}

async fn make_pull_node(
    name: &'static str,
    ollama_url: String,
    policy: Arc<infermesh_core::trust::TrustPolicy>,
) -> (Arc<infermesh_net::mesh::Mesh>, SocketAddr) {
    let backend: Arc<dyn infermesh_core::backend::Backend> =
        Arc::new(OllamaBackend::new(&ollama_url).unwrap());
    make_mesh_node_with_backend_and_trust(name, backend, Some(policy)).await
}

/// Join `spoke` to `hub` and let the hub tell its peers who it is now
/// connected to.
async fn join_hub(
    spoke: &Arc<infermesh_net::mesh::Mesh>,
    hub: &Arc<infermesh_net::mesh::Mesh>,
    hub_addr: SocketAddr,
) {
    let invite =
        infermesh_crypto::invite::InviteData::new(hub_addr, hub.identity().public_key_bytes());
    spoke.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    hub.broadcast_capabilities_if_changed().await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
}

async fn post_pull(proxy: SocketAddr, body: serde_json::Value) -> (u16, String) {
    let resp = reqwest::Client::new()
        .post(format!("http://{proxy}/v1/models/pull"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    (status, resp.text().await.unwrap())
}

fn pulls(count: &Arc<std::sync::atomic::AtomicUsize>) -> usize {
    count.load(std::sync::atomic::Ordering::SeqCst)
}

/// A (originator), a hub, and C (target). A and C each dial the hub and never
/// connect to each other. `target_policy` is built from A and the hub once
/// they exist, since a grant names a key.
struct PullTopology {
    a: Arc<infermesh_net::mesh::Mesh>,
    hub: Arc<infermesh_net::mesh::Mesh>,
    c: Arc<infermesh_net::mesh::Mesh>,
    proxy_a: SocketAddr,
    hub_pulls: Arc<std::sync::atomic::AtomicUsize>,
    c_pulls: Arc<std::sync::atomic::AtomicUsize>,
}

async fn pull_topology(
    hub_policy: impl FnOnce(&Arc<infermesh_net::mesh::Mesh>) -> Arc<infermesh_core::trust::TrustPolicy>,
    target_policy: impl FnOnce(
        &Arc<infermesh_net::mesh::Mesh>,
        &Arc<infermesh_net::mesh::Mesh>,
    ) -> Arc<infermesh_core::trust::TrustPolicy>,
) -> PullTopology {
    init_crypto();
    let (ollama_hub, hub_pulls) = mock_ollama_counting_pulls().await;
    let (ollama_c, c_pulls) = mock_ollama_counting_pulls().await;

    let (a, _) = make_mesh_node("node-a", "http://127.0.0.1:1".to_string()).await;
    let (hub, hub_addr) =
        make_pull_node("hub", format!("http://{ollama_hub}"), hub_policy(&a)).await;
    let (c, _) = make_pull_node(
        "spoke-c",
        format!("http://{ollama_c}"),
        target_policy(&a, &hub),
    )
    .await;

    join_hub(&a, &hub, hub_addr).await;
    join_hub(&c, &hub, hub_addr).await;
    assert_eq!(a.peer_count().await, 1, "A is connected to the hub only");

    let proxy_a = serve_node_proxy(Arc::clone(&a), "node-a").await;
    PullTopology {
        a,
        hub,
        c,
        proxy_a,
        hub_pulls,
        c_pulls,
    }
}

fn open_policy(_: &Arc<infermesh_net::mesh::Mesh>) -> Arc<infermesh_core::trust::TrustPolicy> {
    Arc::new(infermesh_core::trust::TrustPolicy::allow_all())
}

#[tokio::test]
async fn pull_reaches_a_node_two_hops_away_and_runs_only_there() {
    let t = pull_topology(open_policy, |a, _hub| {
        pull_policy_for(&[(a, &["qwen*"], true)])
    })
    .await;

    // By name.
    let (status, body) = post_pull(
        t.proxy_a,
        serde_json::json!({ "model": "qwen2.5-coder", "peer": "spoke-c" }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("pulling manifest") && body.contains("success"),
        "progress from the far node must stream back through the hub: {body}"
    );
    assert_eq!(pulls(&t.c_pulls), 1, "the pull runs on the node named");
    assert_eq!(pulls(&t.hub_pulls), 0, "and not on the node in between");

    // By fingerprint and by full key, which is how a node is named when two
    // share a name.
    let fingerprint = t.c.identity().fingerprint();
    let key = infermesh_core::trust::hex_encode_32(&t.c.identity().public_key_bytes());
    for peer in [fingerprint, key] {
        let (status, body) = post_pull(
            t.proxy_a,
            serde_json::json!({ "model": "qwen2.5-coder", "peer": peer }),
        )
        .await;
        assert_eq!(status, 200, "{body}");
    }
    assert_eq!(pulls(&t.c_pulls), 3);
    assert_eq!(pulls(&t.hub_pulls), 0);
}

#[tokio::test]
async fn far_pull_is_refused_without_the_originators_own_pull_permission() {
    // Each policy is one way of not holding the permission. In every case the
    // target is open by default, so inference would be allowed: only the pull
    // is being refused.
    type Policy = fn(
        &Arc<infermesh_net::mesh::Mesh>,
        &Arc<infermesh_net::mesh::Mesh>,
    ) -> Arc<infermesh_core::trust::TrustPolicy>;
    let cases: [(&str, Policy); 4] = [
        ("no grant at all, only the open default", |_a, _hub| {
            Arc::new(infermesh_core::trust::TrustPolicy::allow_all())
        }),
        (
            "a grant for the models but without allow_pull",
            |a, _hub| pull_policy_for(&[(a, &["*"], false)]),
        ),
        (
            "the permission held by the forwarding hub, not the originator",
            |_a, hub| pull_policy_for(&[(hub, &["*"], true)]),
        ),
        ("the permission scoped to other models", |a, _hub| {
            pull_policy_for(&[(a, &["llama*"], true)])
        }),
    ];

    for (what, policy) in cases {
        let t = pull_topology(open_policy, policy).await;
        let (status, body) = post_pull(
            t.proxy_a,
            serde_json::json!({ "model": "qwen2.5-coder", "peer": "spoke-c" }),
        )
        .await;
        assert_eq!(status, 403, "{what}: {body}");
        assert!(
            body.contains("pull_not_permitted") && body.contains("allow_pull"),
            "{what}: the refusal must name the missing permission: {body}"
        );
        assert_eq!(pulls(&t.c_pulls), 0, "{what}: nothing may be downloaded");
        assert_eq!(pulls(&t.hub_pulls), 0, "{what}");
    }
}

#[tokio::test]
async fn forwarding_node_applies_its_own_policy_to_a_pull() {
    // The target would accept the pull, but the hub only serves A a model
    // family that does not include this one, so it will not carry it.
    let t = pull_topology(
        |a| pull_policy_for(&[(a, &["llama*"], false)]),
        |a, _hub| pull_policy_for(&[(a, &["*"], true)]),
    )
    .await;
    let (status, body) = post_pull(
        t.proxy_a,
        serde_json::json!({ "model": "qwen2.5-coder", "peer": "spoke-c" }),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("permission_denied"), "{body}");
    assert_eq!(pulls(&t.c_pulls), 0);
}

#[tokio::test]
async fn pull_to_an_unknown_node_lists_the_nodes_that_can_be_reached() {
    let t = pull_topology(open_policy, |a, _hub| pull_policy_for(&[(a, &["*"], true)])).await;
    let (status, body) = post_pull(
        t.proxy_a,
        serde_json::json!({ "model": "qwen2.5-coder", "peer": "no-such-node" }),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert!(
        body.contains("hub ("),
        "the connected peer is listed: {body}"
    );
    assert!(
        body.contains("spoke-c (") && body.contains("via hub"),
        "the node past it is listed with its route: {body}"
    );
    assert_eq!(pulls(&t.c_pulls), 0);
}

#[tokio::test]
async fn status_lists_the_nodes_past_each_peer() {
    let t = pull_topology(open_policy, |a, _hub| pull_policy_for(&[(a, &["*"], true)])).await;
    let status: serde_json::Value = reqwest::get(format!("http://{}/v1/status", t.proxy_a))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let peers = status["peers"].as_array().unwrap();
    assert_eq!(peers.len(), 1, "{status}");
    assert_eq!(peers[0]["node_name"], "hub");
    let neighbors = peers[0]["neighbors"].as_array().unwrap();
    assert_eq!(
        neighbors.len(),
        1,
        "the hub's other peer, and not this node itself: {status}"
    );
    assert_eq!(neighbors[0]["node_name"], "spoke-c");
    assert_eq!(neighbors[0]["public_key"], t.c.public_key_hex());
    assert_eq!(
        neighbors[0]["fingerprint"],
        bs58::encode(&t.c.identity().public_key_bytes()[..8]).into_string()
    );
}

#[tokio::test]
async fn pull_anywhere_stays_on_a_connected_peer() {
    // The far node would accept a pull from A and the hub would not. If
    // "anywhere" reached past the hub this would succeed on C.
    let t = pull_topology(open_policy, |a, _hub| pull_policy_for(&[(a, &["*"], true)])).await;
    let (status, body) = post_pull(
        t.proxy_a,
        serde_json::json!({ "model": "qwen2.5-coder", "anywhere": true }),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(
        pulls(&t.c_pulls),
        0,
        "anywhere must not fan out across hops"
    );
    assert_eq!(pulls(&t.hub_pulls), 0);
}

#[tokio::test]
async fn direct_pull_needs_the_permission_too() {
    // One rule for every pull: a connected peer under the open default may
    // run models here and still may not make this node download one.
    let t = pull_topology(open_policy, |_a, _hub| {
        Arc::new(infermesh_core::trust::TrustPolicy::allow_all())
    })
    .await;
    let (status, body) = post_pull(
        t.proxy_a,
        serde_json::json!({ "model": "qwen2.5-coder", "peer": "hub" }),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("pull_not_permitted"), "{body}");
    assert_eq!(pulls(&t.hub_pulls), 0);
}

#[tokio::test]
async fn pulls_are_rate_limited_per_originator() {
    let t = pull_topology(
        |a| pull_policy_for(&[(a, &["*"], true)]),
        |a, _hub| pull_policy_for(&[(a, &["*"], true)]),
    )
    .await;
    let budget = infermesh_net::relay::PULL_REQUESTS_PER_MINUTE as usize;
    for i in 0..budget {
        let (status, body) = post_pull(
            t.proxy_a,
            serde_json::json!({ "model": "qwen2.5-coder", "peer": "hub" }),
        )
        .await;
        assert_eq!(status, 200, "pull {i} is within the budget: {body}");
    }
    let (status, body) = post_pull(
        t.proxy_a,
        serde_json::json!({ "model": "qwen2.5-coder", "peer": "hub" }),
    )
    .await;
    assert_eq!(status, 429, "{body}");
    assert_eq!(pulls(&t.hub_pulls), budget, "the refused pull did not run");
}

/// Send a hand-built pull from the hub to C, as a forwarding node could, and
/// report how C answered: its progress text, or the reason it reset.
async fn raw_pull_from_hub(
    t: &PullTopology,
    header: &infermesh_net::relay::RelayHeader,
    body: &[u8],
) -> Result<String, Option<infermesh_net::relay::RelayResetKind>> {
    let c = t
        .hub
        .connected_peer_by_name("spoke-c")
        .await
        .expect("hub is connected to C");
    let mut recv = infermesh_net::relay::send_relay_request(&c.connection, header, body)
        .await
        .unwrap();
    let mut out = Vec::new();
    let mut buf = vec![0u8; 4096];
    loop {
        match recv.read(&mut buf).await {
            Ok(Some(n)) => out.extend_from_slice(&buf[..n]),
            Ok(None) => return Ok(String::from_utf8_lossy(&out).into_owned()),
            Err(e) => return Err(infermesh_net::relay::classify_read_error(&e)),
        }
    }
}

/// What a dishonest forwarding node can try. The hub holds a live connection
/// to C and has seen A's signed pull; none of that lets it make C download
/// anything A did not ask C for.
#[tokio::test]
async fn forwarder_cannot_forge_alter_or_redirect_a_pull() {
    use infermesh_net::relay::{PullRequestBody, RelayHeader, RelayMethod, RelayResetKind};

    let t = pull_topology(open_policy, |a, _hub| pull_policy_for(&[(a, &["*"], true)])).await;
    let now = infermesh_net::relay::now_unix();
    let a_key = t.a.identity().signing_key();
    let hub_key = t.hub.identity().public_key_bytes();
    let c_hex = infermesh_core::trust::hex_encode_32(&t.c.identity().public_key_bytes());
    let body_for = |model: &str, target: Option<String>| {
        serde_json::to_vec(&PullRequestBody {
            model: model.to_string(),
            target,
        })
        .unwrap()
    };
    let signed_by_a = |body: &[u8], ts: u64| {
        RelayHeader::new(RelayMethod::Pull, true)
            .signed_by(a_key, ts, body, 2)
            .forwarded(&hub_key)
            .unwrap()
    };

    // Baseline: A's own pull, faithfully carried, is accepted.
    let honest = body_for("qwen2.5-coder", Some(c_hex.clone()));
    let ok = raw_pull_from_hub(&t, &signed_by_a(&honest, now), &honest).await;
    assert!(ok.is_ok_and(|b| b.contains("success")));
    assert_eq!(pulls(&t.c_pulls), 1);

    // A different model under A's signature.
    let swapped = body_for("something-else", Some(c_hex.clone()));
    assert_eq!(
        raw_pull_from_hub(&t, &signed_by_a(&honest, now), &swapped).await,
        Err(Some(RelayResetKind::BadRequest)),
        "a body the originator did not sign must be rejected"
    );

    // A's signature with the timestamp moved, as a replay would need once
    // the original is older than the freshness window.
    let mut redated = signed_by_a(&honest, now - 3600);
    redated.origin_ts = Some(now);
    assert_eq!(
        raw_pull_from_hub(&t, &redated, &honest).await,
        Err(Some(RelayResetKind::BadRequest))
    );
    assert_eq!(
        raw_pull_from_hub(&t, &signed_by_a(&honest, now - 3600), &honest).await,
        Err(Some(RelayResetKind::BadRequest)),
        "a pull signed outside the freshness window must be rejected"
    );

    // A pull A signed for no node in particular, delivered by someone else.
    let untargeted = body_for("qwen2.5-coder", None);
    assert_eq!(
        raw_pull_from_hub(&t, &signed_by_a(&untargeted, now), &untargeted).await,
        Err(Some(RelayResetKind::BadRequest)),
        "a forwarded pull that names no target must be rejected"
    );

    // A pull A signed for some other node, delivered to C instead. C does not
    // run it; it is not connected to that node, so it cannot pass it on.
    let elsewhere = body_for("qwen2.5-coder", Some("11".repeat(32)));
    assert_eq!(
        raw_pull_from_hub(&t, &signed_by_a(&elsewhere, now), &elsewhere).await,
        Err(Some(RelayResetKind::TargetUnreachable))
    );

    // The hub signing as itself is judged as the hub, which holds no grant.
    let as_hub = RelayHeader::new(RelayMethod::Pull, true).signed_by(
        t.hub.identity().signing_key(),
        now,
        &honest,
        2,
    );
    assert_eq!(
        raw_pull_from_hub(&t, &as_hub, &honest).await,
        Err(Some(RelayResetKind::PullNotPermitted))
    );

    // No signature at all: with nothing to verify, the request can only be
    // the hub's own, and is refused the same way.
    let unsigned = RelayHeader::new(RelayMethod::Pull, true);
    assert_eq!(
        raw_pull_from_hub(&t, &unsigned, &honest).await,
        Err(Some(RelayResetKind::PullNotPermitted))
    );

    // A's key named as the origin under a signature A did not make.
    let mut forged = signed_by_a(&honest, now);
    forged.origin_sig = Some("00".repeat(64));
    assert_eq!(
        raw_pull_from_hub(&t, &forged, &honest).await,
        Err(Some(RelayResetKind::BadRequest)),
        "a forged signature must be rejected, not judged as the carrier"
    );

    assert_eq!(pulls(&t.c_pulls), 1, "only the honest pull ever ran");
}

#[tokio::test]
async fn neighbors_are_not_told_to_a_peer_the_policy_shuts_out() {
    init_crypto();
    let (a, _) = make_mesh_node("node-a", "http://127.0.0.1:1".to_string()).await;
    // The hub has revoked A: an entry with no models.
    let (hub, hub_addr) = make_pull_node(
        "hub",
        "http://127.0.0.1:1".to_string(),
        pull_policy_for(&[(&a, &[], false)]),
    )
    .await;
    let (c, _) = make_mesh_node("spoke-c", "http://127.0.0.1:1".to_string()).await;
    join_hub(&a, &hub, hub_addr).await;
    join_hub(&c, &hub, hub_addr).await;

    let hub_as_seen_by = |mesh: Arc<infermesh_net::mesh::Mesh>| async move {
        mesh.connected_peer_by_name("hub")
            .await
            .expect("connected to the hub")
            .capabilities
            .neighbors
            .clone()
    };
    assert!(
        hub_as_seen_by(Arc::clone(&a)).await.is_empty(),
        "a revoked peer must not learn who else is connected"
    );
    let seen_by_c = hub_as_seen_by(Arc::clone(&c)).await;
    assert_eq!(seen_by_c.len(), 1, "a peer in good standing is told");
    assert_eq!(seen_by_c[0].name, "node-a");
    assert_eq!(
        seen_by_c[0].key,
        infermesh_core::trust::hex_encode_32(&a.identity().public_key_bytes())
    );
}

#[tokio::test]
async fn pull_permission_is_set_and_cleared_through_the_trust_api() {
    init_crypto();
    let (mesh, _) = make_mesh_node("node-a", "http://127.0.0.1:1".to_string()).await;
    let proxy = serve_node_proxy(Arc::clone(&mesh), "node-a").await;
    let peer = "ab".repeat(32);
    let add = |allow_pull: Option<bool>| {
        let mut edit = serde_json::json!({ "action": "add", "peer": peer, "models": ["qwen*"] });
        if let Some(v) = allow_pull {
            edit["allow_pull"] = serde_json::json!(v);
        }
        async move {
            let resp = reqwest::Client::new()
                .post(format!("http://{proxy}/v1/trust"))
                .json(&edit)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            resp.json::<serde_json::Value>().await.unwrap()
        }
    };
    let key: [u8; 32] = infermesh_core::trust::hex_decode_32(&peer).unwrap();
    let may_pull = || {
        matches!(
            mesh.trust_policy().evaluate_pull(&key, "qwen2.5-coder"),
            infermesh_core::trust::TrustDecision::Allow
        )
    };

    let policy = add(Some(true)).await;
    assert_eq!(policy["grants"][0]["allow_pull"], true);
    assert!(may_pull(), "the live policy must carry the permission");

    // Re-adding without the flag writes the whole entry, so the permission
    // goes: it is never kept by omission.
    let policy = add(None).await;
    assert!(policy["grants"][0].get("allow_pull").is_none(), "{policy}");
    assert!(!may_pull());
}

/// Two spokes joined by a hub whose backend is `hub_backend`. Only spoke C
/// serves `on-c`. Returns spoke B's proxy address, and the meshes so they
/// stay alive for the test.
async fn spokes_through_hub(
    hub_backend: String,
) -> (SocketAddr, Vec<Arc<infermesh_net::mesh::Mesh>>) {
    let ollama_b = mock_ollama(vec!["on-b"], "from-b").await;
    let ollama_c = mock_ollama(vec!["on-c"], "from-c").await;
    let (hub, hub_addr) = make_mesh_node("hub", hub_backend).await;
    let (spoke_b, _) = make_mesh_node("spoke-b", format!("http://{ollama_b}")).await;
    let (spoke_c, _) = make_mesh_node("spoke-c", format!("http://{ollama_c}")).await;
    for (mesh, model) in [(&spoke_b, "on-b"), (&spoke_c, "on-c")] {
        mesh.update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: model.to_string(),
            ..Default::default()
        }])
        .await;
    }

    let invite =
        infermesh_crypto::invite::InviteData::new(hub_addr, hub.identity().public_key_bytes());
    spoke_b.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    spoke_c.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    hub.broadcast_capabilities_if_changed().await;
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    let proxy_b = serve_node_proxy(Arc::clone(&spoke_b), "spoke-b").await;
    (proxy_b, vec![hub, spoke_b, spoke_c])
}

/// #168: a hub run only to relay has no backend to reach. It advertised the
/// spokes' models as reachable through it and then failed every request for
/// them, because it forwarded only when its backend answered "no such model"
/// and a connection failure is not that answer.
#[tokio::test]
async fn relay_only_hub_forwards_when_its_backend_is_unreachable() {
    init_crypto();
    // Nothing listens on port 1.
    let (proxy_b, _meshes) = spokes_through_hub("http://127.0.0.1:1".to_string()).await;
    let client = reqwest::Client::new();

    // The relay carries a streamed and an unstreamed reply the same way, as
    // bytes on one QUIC stream, so one request covers the forwarding path.
    let resp = client
        .post(format!("http://{proxy_b}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "on-c",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "a hub with no backend must pass the request on"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"].as_str().unwrap(),
        "from-c",
        "the answer must come from the spoke that serves it"
    );

    // A model nobody serves is still refused, not passed around.
    let resp = client
        .post(format!("http://{proxy_b}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "nobody-has-this",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_ne!(resp.status(), 200, "an unserved model must not succeed");
}

/// The other side of #168: a hub whose backend was reached and then failed
/// must not hand the request to another peer. The request may already have
/// run, so the failure goes back to the caller.
#[tokio::test]
async fn hub_does_not_forward_when_its_backend_was_reached_and_failed() {
    init_crypto();
    // Reachable, and answers every inference call with 500.
    let broken = broken_ollama(vec!["on-c"]).await;
    let (proxy_b, _meshes) = spokes_through_hub(format!("http://{broken}")).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{proxy_b}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "on-c",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let text = resp.text().await.unwrap();
    // Spoke B may route straight to nobody but the hub: it has no link to C.
    assert_eq!(status, 502, "a failed backend is reported, got {text}");
    assert!(
        !text.contains("from-c"),
        "the request must not have been run on another peer: {text}"
    );
}
