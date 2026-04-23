use axum::Router;
use axum::routing::get;
use meshgpu::proxy::{AppState, RouterConfig, create_router_with_config};
use meshgpu_core::ollama_client::OllamaClient;
use std::net::SocketAddr;
use tokio::net::TcpListener;

fn init_crypto() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn no_mesh_state(ollama_url: &str) -> AppState {
    AppState {
        ollama: OllamaClient::new(ollama_url),
        mesh: None,
        api_key: None,
        node_name: "test-node".to_string(),
    }
}

#[tokio::test]
async fn test_health_endpoint_returns_200_ok() {
    init_crypto();
    let state = no_mesh_state("http://localhost:11434");
    let app = create_router_with_config(
        state,
        RouterConfig {
            allowed_origins: vec![],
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
