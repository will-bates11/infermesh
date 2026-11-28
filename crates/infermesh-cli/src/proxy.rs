use axum::Json;
use axum::Router;
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post};
use infermesh_core::backend::Backend;
use infermesh_core::openai_types::{ErrorBody, ErrorResponse};
use infermesh_net::mesh::Mesh;
use serde::de::DeserializeOwned;
use std::sync::Arc;
use std::time::Instant;
use tower_http::cors::{AllowHeaders, AllowMethods, AllowOrigin, CorsLayer};
use tracing::Instrument;

use crate::auth::{AuthOutcome, AuthState, CallerId};

/// HTTP header name used to surface the per-request id back to clients and
/// to ingest a caller-provided id (e.g. from an API gateway). Lower-case
/// because axum's HeaderMap is case-insensitive but matching is stricter.
const REQUEST_ID_HEADER: &str = "x-request-id";

/// Maximum HTTP request body size accepted by the proxy. Matches the relay
/// stream cap so we never accept a request we cannot forward to a peer.
pub const MAX_REQUEST_BODY_BYTES: usize = 32 * 1024 * 1024;

use crate::handlers;
use crate::prom_metrics;

#[derive(Clone)]
pub struct AppState {
    /// Inference backend the proxy speaks to for local /v1/* requests.
    /// Boxed as a trait object so callers can swap Ollama for an
    /// OpenAI-compatible server (vLLM, llama.cpp, MLX, ...) at startup.
    pub backend: Arc<dyn Backend>,
    pub mesh: Option<Arc<Mesh>>,
    /// HTTP API authentication (named keys + per-key quotas). When no key is
    /// configured this is disabled and /v1/* routes are unauthenticated.
    pub auth: Arc<AuthState>,
    /// This node's display name (from node_name.txt or hostname).
    pub node_name: String,
}

/// JSON extractor that maps parse failures to OpenAI's error format.
pub struct OaiJson<T>(pub T);

impl<T, S> FromRequest<S> for OaiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = (StatusCode, Json<ErrorResponse>);

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        Json::<T>::from_request(req, state)
            .await
            .map(|Json(v)| OaiJson(v))
            .map_err(|e| {
                // A body over the limit is 413, which is what clients branch
                // on and what the threat model documents. Every other
                // rejection (malformed JSON, wrong content type, a missing
                // field) stays 400 as before.
                if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    return (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        Json(ErrorResponse {
                            error: ErrorBody {
                                message: format!(
                                    "Request body exceeds the {} MiB limit",
                                    MAX_REQUEST_BODY_BYTES / (1024 * 1024)
                                ),
                                r#type: "invalid_request_error".to_string(),
                                code: Some("request_too_large".to_string()),
                            },
                        }),
                    );
                }
                (
                    StatusCode::BAD_REQUEST,
                    Json(ErrorResponse {
                        error: ErrorBody {
                            message: format!("{e}"),
                            r#type: "invalid_request_error".to_string(),
                            code: Some("invalid_request".to_string()),
                        },
                    }),
                )
            })
    }
}

/// `path` label for a request no route matched.
pub const UNMATCHED_PATH_LABEL: &str = "unmatched";

async fn health() -> &'static str {
    "ok"
}

/// Answer for a path no route matches.
///
/// Every handled error uses the OpenAI error envelope and SDKs parse it to
/// build their exception. An unmatched path answered 404 with an empty body,
/// which they report as a JSON decode failure instead of a not-found.
async fn not_found(method: axum::http::Method, uri: axum::http::Uri) -> Response {
    let path = uri.path();
    let mut message = format!("Unknown route: {method} {path}");
    // Newer OpenAI SDKs default to the Responses API, so this is the unknown
    // route a new user is most likely to hit. Say what to use instead.
    if path == "/v1/responses" || path.starts_with("/v1/responses/") {
        message.push_str(
            ". The Responses API is not supported; use /v1/chat/completions \
             (in the OpenAI SDK, client.chat.completions.create)",
        );
    }
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse {
            error: ErrorBody {
                message,
                r#type: "invalid_request_error".to_string(),
                code: Some("unknown_route".to_string()),
            },
        }),
    )
        .into_response()
}

/// Middleware that records per-request Prometheus counters and latency histograms.
///
/// The `path` label is the route template that matched (`/v1/models/{*id}`),
/// never the request's own path. Labelling by the raw path let any caller,
/// with or without a key, mint a new counter and a new twelve-bucket
/// histogram per distinct URL, held for the life of the process: unbounded
/// memory from unauthenticated requests, and a `/metrics` page that grew
/// with them. Everything no route matches shares one label.
async fn metrics_middleware(request: Request<axum::body::Body>, next: Next) -> Response {
    let path = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| UNMATCHED_PATH_LABEL.to_string());
    let start = Instant::now();
    let response = next.run(request).await;
    let elapsed = start.elapsed().as_secs_f64();
    let status = response.status().as_u16().to_string();

    prom_metrics::REQUEST_TOTAL
        .with_label_values(&[&path, &status])
        .inc();
    prom_metrics::REQUEST_DURATION
        .with_label_values(&[&path])
        .observe(elapsed);

    response
}

/// Middleware that assigns a per-request id, opens a tracing span around
/// the request, and echoes the id back in the `X-Request-Id` response
/// header. Honors a caller-provided `X-Request-Id` if present so callers
/// (gateways, test harnesses) can propagate their own identifier across the
/// local-then-mesh path. The span's `request_id` field shows up on every
/// log line emitted while the request is in flight.
async fn request_id_middleware(mut request: Request<axum::body::Body>, next: Next) -> Response {
    let request_id = request
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|s| is_safe_request_id(s))
        .map(|s| s.to_string())
        .unwrap_or_else(generate_request_id);

    // Make the id discoverable to handlers via the request extensions and
    // header in case downstream code (e.g. relay header construction) wants it.
    request.headers_mut().insert(
        REQUEST_ID_HEADER,
        HeaderValue::from_str(&request_id).unwrap_or_else(|_| HeaderValue::from_static("invalid")),
    );
    let path = request.uri().path().to_string();
    let method = request.method().clone();

    let span = tracing::info_span!("http_request", request_id = %request_id, %method, path = %path);
    let response_id = request_id.clone();
    let mut response = async move { next.run(request).await }
        .instrument(span)
        .await;

    if let Ok(value) = HeaderValue::from_str(&response_id) {
        response.headers_mut().insert(REQUEST_ID_HEADER, value);
    }
    response
}

fn generate_request_id() -> String {
    format!("req_{}", uuid::Uuid::new_v4().simple())
}

/// Caller-provided request ids are surfaced in logs and echoed back, so we
/// only accept ASCII alphanumerics and a small set of separators. Anything
/// else falls through to a generated id.
fn is_safe_request_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

/// Middleware that enforces Bearer token authentication when one or more API
/// keys are configured. Requests without a matching token receive 401; a
/// matched key over its per-minute quota receives 429. On success the request
/// is attributed to the matched key (per-key request counter + Prometheus
/// label).
async fn auth_middleware(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::auth::bearer_token);

    match state.auth.authenticate(token) {
        AuthOutcome::Disabled => {
            request.extensions_mut().insert(CallerId(None));
            next.run(request).await
        }
        AuthOutcome::Authorized(idx) => {
            request.extensions_mut().insert(CallerId(Some(idx)));
            let response = next.run(request).await;
            state.auth.record_request(idx, response.status().as_str());
            response
        }
        AuthOutcome::RateLimited(idx, retry_after_secs) => {
            let name = state.auth.key_name(idx).to_string();
            prom_metrics::REQUESTS_BY_KEY
                .with_label_values(&[name.as_str(), "429"])
                .inc();
            (
                StatusCode::TOO_MANY_REQUESTS,
                // The bucket's refill time is known exactly, so say it.
                // Retry middleware honours this and otherwise falls back to
                // blind backoff, which on a small per-minute quota either
                // hammers the node or waits far longer than it needs to.
                [(
                    axum::http::header::RETRY_AFTER,
                    retry_after_secs.to_string(),
                )],
                Json(ErrorResponse {
                    error: ErrorBody {
                        message: "Per-key request rate limit exceeded".to_string(),
                        r#type: "rate_limit_error".to_string(),
                        code: Some("rate_limit_exceeded".to_string()),
                    },
                }),
            )
                .into_response()
        }
        AuthOutcome::Unauthenticated => (
            StatusCode::UNAUTHORIZED,
            Json(ErrorResponse {
                error: ErrorBody {
                    message: "Invalid or missing API key".to_string(),
                    r#type: "authentication_error".to_string(),
                    code: Some("invalid_api_key".to_string()),
                },
            }),
        )
            .into_response(),
    }
}

/// Refuse a caller whose key does not carry the admin scope.
///
/// Layered inside `auth_middleware`, which has already authenticated the
/// request and recorded who it is. Answers 403 rather than 401 so a client can
/// tell that its key is valid and the action is what is not permitted.
async fn require_admin_middleware(
    State(state): State<AppState>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    // A missing extension means the request did not pass through
    // `auth_middleware`. That is a wiring mistake, and it must fail closed:
    // defaulting to "unauthenticated node" here would grant admin.
    let admitted = request
        .extensions()
        .get::<CallerId>()
        .is_some_and(|caller| state.auth.is_admin(*caller));
    if admitted {
        return next.run(request).await;
    }
    (
        StatusCode::FORBIDDEN,
        Json(ErrorResponse {
            error: ErrorBody {
                message: "This API key is limited to inference. This endpoint needs a key \
                          with scope = \"admin\"."
                    .to_string(),
                r#type: "permission_error".to_string(),
                code: Some("insufficient_scope".to_string()),
            },
        }),
    )
        .into_response()
}

/// Build a CORS layer from a list of allowed origin strings.
///
/// Semantics:
///   - List contains exactly `["*"]`: permissive (all origins allowed).
///   - List is empty: no origins allowed (an explicit lockout). Use this in
///     environments that talk to the API directly (curl, server-side clients)
///     and want browser callers blocked.
///   - Otherwise: only listed origins allowed.
fn build_cors(allowed_origins: &[String]) -> CorsLayer {
    if allowed_origins.iter().any(|o| o == "*") {
        return CorsLayer::permissive();
    }

    let origins: Vec<axum::http::HeaderValue> = allowed_origins
        .iter()
        .filter_map(|o| o.parse().ok())
        .collect();

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods(AllowMethods::mirror_request())
        .allow_headers(AllowHeaders::mirror_request())
}

#[derive(Default)]
pub struct RouterConfig {
    pub allowed_origins: Vec<String>,
    /// Put `/metrics` behind the same Bearer-token check as `/v1/*`.
    ///
    /// The endpoint labels counters with API-key names, per-key request and
    /// 429 totals, peer names and routing scores. On a node that requires a
    /// key for `/v1/status`, serving all of that unauthenticated is the one
    /// hole in an otherwise consistent perimeter. Resolved by
    /// `MetricsConfig::requires_auth`, which defaults it to whether the node
    /// authenticates its API at all.
    pub metrics_require_auth: bool,
}

pub fn create_router_with_config(state: AppState, config: RouterConfig) -> Router {
    // Routes that decide who is in the mesh and what they may use. Any valid
    // key used to reach these; they now need the admin scope. A new
    // management route belongs here, not in `api_routes` below.
    let admin_routes = Router::new()
        .route("/v1/models/pull", post(handlers::pull::pull_model))
        .route("/v1/peers", post(handlers::peers::add_peer))
        .route(
            "/v1/peers/{fingerprint}",
            delete(handlers::peers::remove_peer),
        )
        .route("/v1/invite", post(handlers::invite::create_invite))
        .route(
            "/v1/trust",
            get(handlers::trust::get_trust).post(handlers::trust::edit_trust),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_admin_middleware,
        ));

    let api_routes = Router::new()
        .route("/v1/models", get(handlers::models::list_models))
        // A wildcard, not a single segment: model ids can contain slashes
        // (`hf.co/org/name:tag`). The static `/v1/models/pull` route still
        // wins for that exact path.
        .route("/v1/models/{*id}", get(handlers::models::get_model))
        .route(
            "/v1/chat/completions",
            post(handlers::chat_completions::chat_completions),
        )
        .route("/v1/completions", post(handlers::completions::completions))
        .route("/v1/embeddings", post(handlers::embeddings::embeddings))
        // Open to every key, but the handler serves an inference key a
        // reduced view.
        .route("/v1/status", get(handlers::status::status))
        .merge(admin_routes)
        // Added last so it is outermost: it authenticates the request and
        // sets `CallerId` before `require_admin_middleware` reads it.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    // Built separately from the always-open routes so it can be layered with
    // the auth middleware without dragging `/health` and the dashboard assets
    // behind a key as well.
    let mut metrics_route = Router::new().route("/metrics", get(handlers::metrics::metrics));
    if config.metrics_require_auth {
        // Admin as well as authenticated: the endpoint names every key and
        // every peer, which is exactly what the reduced status view withholds
        // from an inference key.
        metrics_route = metrics_route
            .layer(middleware::from_fn_with_state(
                state.clone(),
                require_admin_middleware,
            ))
            .layer(middleware::from_fn_with_state(
                state.clone(),
                auth_middleware,
            ));
    }

    Router::new()
        .route("/health", get(health))
        .merge(metrics_route)
        // Opening the proxy's address in a browser is the first thing anyone
        // tries, and a bare 404 gives no hint that there is a UI at all.
        .route("/", get(|| async { Redirect::temporary("/dashboard") }))
        // The dashboard page itself is static and unauthenticated (it holds no
        // secrets); the `/v1/status` data it fetches stays behind the API-key
        // auth layer, and the page prompts for the key when it gets a 401.
        // Its script and stylesheet are separate routes so the page can carry
        // a `script-src 'self'` policy with no inline-script exemption.
        .route("/dashboard", get(handlers::dashboard::dashboard))
        .route(
            "/dashboard/app.css",
            get(handlers::dashboard::dashboard_css),
        )
        .route("/dashboard/app.js", get(handlers::dashboard::dashboard_js))
        .route(
            "/dashboard/md.js",
            get(handlers::dashboard::dashboard_md_js),
        )
        .merge(api_routes)
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .layer(middleware::from_fn(metrics_middleware))
        // Request-id middleware is added LAST so it's the OUTERMOST layer.
        // Layers wrap inside-out, so this guarantees the tracing span enters
        // before metrics_middleware records its first log line.
        .layer(middleware::from_fn(request_id_middleware))
        .layer(build_cors(&config.allowed_origins))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::is_safe_request_id;

    #[test]
    fn safe_request_id_accepts_typical_values() {
        assert!(is_safe_request_id("abc123"));
        assert!(is_safe_request_id("req_abcdef"));
        assert!(is_safe_request_id("trace-001:span-002"));
    }

    #[test]
    fn safe_request_id_rejects_unsafe_input() {
        assert!(!is_safe_request_id(""));
        assert!(!is_safe_request_id("has space"));
        assert!(!is_safe_request_id("has\nnewline"));
        assert!(!is_safe_request_id("control\x01char"));
        assert!(!is_safe_request_id(&"a".repeat(129)));
    }
}
