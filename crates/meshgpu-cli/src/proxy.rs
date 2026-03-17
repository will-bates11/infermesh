use axum::Router;
use axum::routing::{get, post};
use meshgpu_core::ollama_client::OllamaClient;

use crate::handlers;

#[derive(Clone)]
pub struct AppState {
    pub ollama: OllamaClient,
}

async fn health() -> &'static str {
    "ok"
}

pub fn create_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/v1/models", get(handlers::models::list_models))
        .route(
            "/v1/chat/completions",
            post(handlers::chat_completions::chat_completions),
        )
        .route(
            "/v1/completions",
            post(handlers::completions::completions),
        )
        .with_state(state)
}
