use serde::Deserialize;
use std::path::Path;

/// Error returned by [`Config::load`]. A missing config file is not an error
/// (defaults apply); a present-but-unreadable or malformed file is, so the
/// daemon fails closed instead of silently running with default (open)
/// settings.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("failed to parse config {path}: {source}")]
    Parse {
        path: String,
        source: toml::de::Error,
    },
    #[error("unrecognized backend kind {kind:?} in {path}; expected one of: ollama, openai, auto")]
    UnknownBackendKind { path: String, kind: String },
    #[error(
        "{path} sets [metrics] require_auth = true but configures no API keys, so \
         nothing could present one and /metrics would stay open. Add an [auth] \
         api_key or [[auth.keys]] entry, or remove the setting."
    )]
    MetricsAuthWithoutKeys { path: String },
    #[error(
        "unrecognized scope {scope:?} for API key {name:?} in {path}; expected one of: \
         inference, admin"
    )]
    UnknownKeyScope {
        path: String,
        name: String,
        scope: String,
    },
}

/// Backend kinds the daemon knows how to build. An unrecognized kind (a typo,
/// or an unsupported name like "vllm") is a configuration error rather than
/// something to silently coerce to ollama, which would route inference to the
/// wrong protocol/endpoint with no signal to the operator.
pub const KNOWN_BACKEND_KINDS: [&str; 3] = ["ollama", "openai", "auto"];

#[derive(Debug, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub proxy: ProxyConfig,
    #[serde(default)]
    pub ollama: OllamaConfig,
    /// Inference-backend selection. Optional; when absent, the daemon
    /// uses the kind/url implied by the `[ollama]` block to preserve
    /// pre-Phase-B behavior. New deployments should configure
    /// `[backend]` explicitly.
    #[serde(default)]
    pub backend: BackendConfig,
    #[serde(default)]
    pub timeouts: TimeoutsConfig,
    #[serde(default)]
    pub auth: AuthConfig,
    #[serde(default)]
    pub cors: CorsConfig,
    #[serde(default)]
    pub mesh: MeshConfig,
    #[serde(default)]
    pub metrics: MetricsConfig,
}

#[derive(Debug, Deserialize)]
pub struct ProxyConfig {
    #[serde(default = "default_proxy_host")]
    pub host: String,
    #[serde(default = "default_proxy_port")]
    pub port: u16,
}

fn default_proxy_host() -> String {
    "127.0.0.1".to_string()
}

fn default_proxy_port() -> u16 {
    8080
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            host: default_proxy_host(),
            port: default_proxy_port(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct OllamaConfig {
    #[serde(default = "default_ollama_url")]
    pub url: String,
}

fn default_ollama_url() -> String {
    "http://localhost:11434".to_string()
}

impl Default for OllamaConfig {
    fn default() -> Self {
        Self {
            url: default_ollama_url(),
        }
    }
}

/// Inference-backend configuration.
///
/// Decoupled from [`OllamaConfig`] so a daemon can point at any
/// OpenAI-compatible server (vLLM, llama.cpp's `llama-server`,
/// mlx-lm.server, LiteLLM, LM Studio, etc.) without renaming
/// `[ollama]` for everyone with an existing config file.
///
/// When `[backend]` is omitted, InferMesh behaves as before: it talks
/// Ollama protocol at the URL from `[ollama]`. When `[backend]` is
/// present, its values take precedence.
#[derive(Debug, Deserialize, Clone)]
pub struct BackendConfig {
    /// Backend kind. One of:
    ///   * `"ollama"`: talk Ollama's native /api/* endpoints (default for `[backend]`)
    ///   * `"openai"`: talk any OpenAI-compatible server
    ///   * `"auto"`: probe known ports and pick the first that responds
    #[serde(default = "default_backend_kind")]
    pub kind: String,
    /// Backend base URL. Optional; when None, falls back to `[ollama] url`
    /// for ollama backends, or auto-detect defaults for openai backends.
    #[serde(default)]
    pub url: Option<String>,
    /// Bearer token for OpenAI-compatible servers that require auth
    /// (hosted endpoints, etc). Local servers usually leave this empty.
    #[serde(default)]
    pub api_key: Option<String>,
}

fn default_backend_kind() -> String {
    // When the [backend] section is present without an explicit kind,
    // default to ollama so omitting kind in a fresh config still works.
    "ollama".to_string()
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            kind: default_backend_kind(),
            url: None,
            api_key: None,
        }
    }
}

impl BackendConfig {
    /// Resolve the effective URL for the backend, honoring `[ollama] url`
    /// as a fallback for the ollama kind and a sensible default for
    /// openai when nothing is configured.
    pub fn resolved_url(&self, ollama: &OllamaConfig) -> String {
        if let Some(u) = &self.url {
            return u.trim_end_matches('/').to_string();
        }
        match self.kind.as_str() {
            "openai" => "http://localhost:8000".to_string(),
            // ollama and auto both base off the ollama URL (auto probes from
            // there). Config::load rejects any other kind up front.
            _ => ollama.url.trim_end_matches('/').to_string(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct TimeoutsConfig {
    /// Request timeout for Ollama API calls in seconds.
    #[serde(default = "default_ollama_request_secs")]
    pub ollama_request_secs: u64,
    /// Per-peer connection timeout during startup reconnect in seconds.
    #[serde(default = "default_peer_connect_secs")]
    pub peer_connect_secs: u64,
    /// Timeout for the `infermesh status` CLI request in seconds.
    #[serde(default = "default_status_cli_secs")]
    pub status_cli_secs: u64,
    /// How often a node re-reads its backend's model list and, if it changed,
    /// pushes the new list to connected peers. Bounds how long a model pulled
    /// onto this node stays invisible to the rest of the mesh.
    #[serde(default = "default_capability_refresh_secs")]
    pub capability_refresh_secs: u64,
    /// How often each side pings an otherwise-idle mesh connection. Must be at
    /// most half of `peer_idle_timeout_secs`, or connections expire before
    /// they can be kept alive.
    #[serde(default = "default_peer_keepalive_secs")]
    pub peer_keepalive_secs: u64,
    /// How long a mesh connection may go unacknowledged before QUIC declares
    /// it dead. This is what bounds how long a request already routed to a
    /// peer that died without closing will stall before failing over, so
    /// raising it for a flaky link trades responsiveness for tolerance.
    #[serde(default = "default_peer_idle_timeout_secs")]
    pub peer_idle_timeout_secs: u64,
    /// How long a daemon told to stop waits for requests already in flight
    /// to finish before it exits anyway. Zero stops at once, as it always
    /// used to. Keep this below the stop timeout of whatever supervises the
    /// daemon (Docker's default is 10 seconds), or the supervisor kills it
    /// first and the drain achieves nothing.
    #[serde(default = "default_shutdown_drain_secs")]
    pub shutdown_drain_secs: u64,
}

fn default_shutdown_drain_secs() -> u64 {
    30
}

fn default_peer_keepalive_secs() -> u64 {
    2
}

fn default_peer_idle_timeout_secs() -> u64 {
    10
}

/// Optional API key authentication for the HTTP proxy.
///
/// Two forms, which may be combined:
///   - `api_key`: a single shared Bearer token (the original form). Kept for
///     backward compatibility; internally it is treated as a key named
///     `"default"`, and it always carries the admin scope.
///   - `keys`: multiple named keys (`[[auth.keys]]`), each identifying a
///     distinct caller so usage can be attributed and a per-key request-rate
///     quota applied. A named key is limited to inference unless it sets
///     `scope = "admin"`.
///
/// If neither is set, the HTTP API is unauthenticated (unchanged default).
#[derive(Debug, Deserialize, Default)]
pub struct AuthConfig {
    /// If set, all /v1/* requests must include `Authorization: Bearer <api_key>`.
    pub api_key: Option<String>,
    /// Named API keys. Each is a distinct caller for attribution and quotas.
    #[serde(default)]
    pub keys: Vec<ApiKeyConfig>,
}

impl AuthConfig {
    /// Whether any usable key is configured, and so whether the HTTP API is
    /// authenticated at all. Mirrors what the proxy's auth state does with the
    /// same config: an empty secret is not a key, it is a typo.
    pub fn has_any_key(&self) -> bool {
        self.api_key.as_ref().is_some_and(|k| !k.is_empty())
            || self.keys.iter().any(|k| !k.key.is_empty())
    }
}

/// A single named API key.
#[derive(Debug, Deserialize, Clone)]
pub struct ApiKeyConfig {
    /// Human-readable caller name used for usage attribution (e.g. in
    /// `/v1/status` and Prometheus labels). Should be unique.
    pub name: String,
    /// The secret Bearer token this caller presents.
    pub key: String,
    /// Optional per-minute request quota for this caller, enforced by a
    /// token-bucket limiter. `None` means unlimited.
    #[serde(default)]
    pub rate_per_minute: Option<u32>,
    /// What this key may do: `"inference"` or `"admin"`. Absent means
    /// inference, so a key handed to someone to run completions cannot also
    /// change who is in the mesh. Kept as a string and validated in
    /// [`Config::load`] so a typo is reported against the key it belongs to.
    #[serde(default)]
    pub scope: Option<String>,
}

impl ApiKeyConfig {
    /// The scope this entry asks for. `Err` carries the unrecognized value.
    pub fn resolved_scope(&self) -> Result<KeyScope, String> {
        match self.scope.as_deref() {
            None => Ok(KeyScope::Inference),
            Some(raw) => KeyScope::parse(raw).ok_or_else(|| raw.to_string()),
        }
    }
}

/// What an API key is allowed to do.
///
/// The split exists because the management routes (minting invites, adding
/// and removing peers, editing the trust policy, pulling models onto peers)
/// decide who is in the mesh and what they may use. A key issued so someone
/// can run completions must not carry that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyScope {
    /// Chat, completions, embeddings, the model list, and a reduced status.
    Inference,
    /// Everything, including the management routes and `/metrics`.
    Admin,
}

impl KeyScope {
    /// Parse the config spelling. Exact match only: accepting near misses
    /// would mean guessing which privilege level a typo was meant to be.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "inference" => Some(Self::Inference),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inference => "inference",
            Self::Admin => "admin",
        }
    }
}

/// Prometheus `/metrics` exposure.
///
/// The endpoint carries more than throughput numbers: it labels counters with
/// configured API-key *names* and each key's request and 429 totals, and it
/// labels mesh counters with peer names and routing scores. None of that is
/// reachable through the authenticated API without credentials, so on a node
/// that has decided its API needs a key, leaving `/metrics` open contradicts
/// that decision.
///
/// Scraping metrics unauthenticated is a normal pattern when the endpoint is
/// on a private interface, so this stays configurable. What it must not be is
/// unavailable: before this existed, an operator could not close the gap at
/// all, because InferMesh serves everything from one listener.
#[derive(Debug, Deserialize, Default)]
pub struct MetricsConfig {
    /// Whether `/metrics` requires the same Bearer token as `/v1/*`.
    ///
    /// Unset (the default) means "follow `[auth]`": protected when any API key
    /// is configured, open when the API itself is open. Set it explicitly to
    /// override, e.g. `require_auth = false` to keep an existing scraper
    /// working against an authenticated node on a trusted network.
    #[serde(default)]
    pub require_auth: Option<bool>,
}

impl MetricsConfig {
    /// Whether the operator asked for protection that the rest of the config
    /// cannot deliver. Requiring a key on `/metrics` with no key configured is
    /// not a stricter posture: the auth layer admits every caller when no keys
    /// exist, so the setting reads as protection and provides none. Refused at
    /// load rather than left as a silent no-op.
    pub fn asks_for_unenforceable_auth(&self, auth_enabled: bool) -> bool {
        self.require_auth == Some(true) && !auth_enabled
    }

    /// Resolve the effective setting for a node whose API-key auth is or is
    /// not enabled.
    pub fn requires_auth(&self, auth_enabled: bool) -> bool {
        self.require_auth.unwrap_or(auth_enabled)
    }

    /// Whether the operator turned protection off on a node that does
    /// authenticate its API. Worth saying out loud at startup, because it is
    /// the one combination where `/metrics` discloses things the rest of the
    /// API refuses to.
    pub fn is_explicit_opt_out(&self, auth_enabled: bool) -> bool {
        auth_enabled && self.require_auth == Some(false)
    }
}

/// CORS configuration for the HTTP proxy.
#[derive(Debug, Deserialize)]
pub struct CorsConfig {
    /// Allowed origins. Defaults to permissive localhost origins.
    #[serde(default = "default_cors_origins")]
    pub allowed_origins: Vec<String>,
}

fn default_cors_origins() -> Vec<String> {
    vec![
        "http://localhost".to_string(),
        "http://127.0.0.1".to_string(),
        "http://localhost:3000".to_string(),
        "http://localhost:8080".to_string(),
    ]
}

impl Default for CorsConfig {
    fn default() -> Self {
        Self {
            allowed_origins: default_cors_origins(),
        }
    }
}

/// Mesh networking configuration.
#[derive(Debug, Deserialize)]
pub struct MeshConfig {
    /// QUIC listener port for mesh connections.
    #[serde(default = "default_mesh_port")]
    pub port: u16,
    /// Routing-score weights. Defaults reproduce the historical formula.
    #[serde(default)]
    pub routing: RoutingConfig,
}

fn default_mesh_port() -> u16 {
    9990
}

impl Default for MeshConfig {
    fn default() -> Self {
        Self {
            port: default_mesh_port(),
            routing: RoutingConfig::default(),
        }
    }
}

/// Tunables for the per-peer routing score. Smaller values mean the peer
/// looks more attractive in the score; larger values penalize it.
#[derive(Debug, Deserialize, Clone)]
pub struct RoutingConfig {
    /// Milliseconds added to the score for each in-flight request to a peer.
    /// Higher values spread load more aggressively.
    #[serde(default = "default_active_request_penalty")]
    pub active_request_penalty_ms: u64,
    /// Weight applied to the lifetime failure ratio (failures / total).
    /// 1000 means a peer that has failed 100% of its lifetime requests gets
    /// a 1000ms penalty.
    #[serde(default = "default_lifetime_failure_weight")]
    pub lifetime_failure_weight: u64,
    /// Milliseconds added to the score for each consecutive failure since
    /// the last success. Resets on the next success. This keeps a currently
    /// broken peer from being chosen even if its lifetime stats look fine.
    #[serde(default = "default_recent_failure_penalty")]
    pub recent_failure_penalty_ms: u64,
    /// Milliseconds added when a peer reports which models it currently holds
    /// in memory and the requested one is not among them, so serving it means
    /// loading from disk first. Peers that do not report residency at all are
    /// never charged this. Set to 0 to ignore residency when routing.
    #[serde(default = "default_cold_model_penalty")]
    pub cold_model_penalty_ms: u64,
    /// Milliseconds added when a peer reports resident models and none of them
    /// have any bytes on an accelerator. A peer with nothing loaded is not
    /// charged this: an idle GPU node reports no VRAM in use, which says
    /// nothing about whether it has one. Set to 0 to ignore accelerators when
    /// routing.
    #[serde(default = "default_cpu_only_penalty")]
    pub cpu_only_penalty_ms: u64,
}

fn default_active_request_penalty() -> u64 {
    200
}
fn default_lifetime_failure_weight() -> u64 {
    1000
}
fn default_recent_failure_penalty() -> u64 {
    500
}
fn default_cold_model_penalty() -> u64 {
    5_000
}
fn default_cpu_only_penalty() -> u64 {
    2_000
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            active_request_penalty_ms: default_active_request_penalty(),
            lifetime_failure_weight: default_lifetime_failure_weight(),
            recent_failure_penalty_ms: default_recent_failure_penalty(),
            cold_model_penalty_ms: default_cold_model_penalty(),
            cpu_only_penalty_ms: default_cpu_only_penalty(),
        }
    }
}

fn default_ollama_request_secs() -> u64 {
    300
}
fn default_peer_connect_secs() -> u64 {
    10
}
fn default_status_cli_secs() -> u64 {
    5
}

fn default_capability_refresh_secs() -> u64 {
    30
}

impl Default for TimeoutsConfig {
    fn default() -> Self {
        Self {
            ollama_request_secs: default_ollama_request_secs(),
            peer_connect_secs: default_peer_connect_secs(),
            status_cli_secs: default_status_cli_secs(),
            capability_refresh_secs: default_capability_refresh_secs(),
            peer_keepalive_secs: default_peer_keepalive_secs(),
            peer_idle_timeout_secs: default_peer_idle_timeout_secs(),
            shutdown_drain_secs: default_shutdown_drain_secs(),
        }
    }
}

impl Config {
    /// Load from `infermesh.toml` in the given directory.
    ///
    /// Fails **closed**: a missing file yields defaults, but a file that
    /// exists and cannot be read or parsed returns an error instead of
    /// silently reverting to defaults. The default config has no API key and
    /// permissive CORS, so a typo must not be allowed to quietly strip an
    /// operator's `[auth]`/`[cors]` settings. Individual sections are
    /// `#[serde(default)]`, so a partial config merges over defaults rather
    /// than being rejected wholesale.
    pub fn load(data_dir: &Path) -> Result<Self, ConfigError> {
        let path = data_dir.join("infermesh.toml");
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(ConfigError::Io {
                    path: path.display().to_string(),
                    source,
                });
            }
        };
        let config: Config = toml::from_str(&content).map_err(|source| ConfigError::Parse {
            path: path.display().to_string(),
            source,
        })?;

        // Fail closed on an unrecognized backend kind. Coercing it to ollama
        // (the historical catch-all) would silently talk the wrong protocol at
        // the wrong URL, so a typo like `kind = "vllm"` must stop the daemon
        // rather than route inference somewhere the operator did not intend.
        if !KNOWN_BACKEND_KINDS.contains(&config.backend.kind.as_str()) {
            return Err(ConfigError::UnknownBackendKind {
                path: path.display().to_string(),
                kind: config.backend.kind.clone(),
            });
        }

        // Asking for a key on /metrics without configuring one reads as
        // protection and delivers none: with no keys the auth layer admits
        // every caller. Refuse rather than let the setting sit there doing
        // nothing while the operator believes the endpoint is closed.
        if config
            .metrics
            .asks_for_unenforceable_auth(config.auth.has_any_key())
        {
            return Err(ConfigError::MetricsAuthWithoutKeys {
                path: path.display().to_string(),
            });
        }

        // Fail closed on an unrecognized key scope. Falling back to either
        // scope would be a guess about privilege: admin hands out management
        // access nobody asked for, inference silently breaks a key the
        // operator meant to administer with.
        for key in &config.auth.keys {
            if let Err(scope) = key.resolved_scope() {
                return Err(ConfigError::UnknownKeyScope {
                    path: path.display().to_string(),
                    name: key.name.clone(),
                    scope,
                });
            }
        }

        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn default_proxy_host() {
        assert_eq!(Config::default().proxy.host, "127.0.0.1");
    }

    #[test]
    fn default_proxy_port() {
        assert_eq!(Config::default().proxy.port, 8080);
    }

    #[test]
    fn default_ollama_url() {
        assert_eq!(Config::default().ollama.url, "http://localhost:11434");
    }

    #[test]
    fn default_timeout_values() {
        let t = TimeoutsConfig::default();
        assert_eq!(t.ollama_request_secs, 300);
        assert_eq!(t.peer_connect_secs, 10);
        assert_eq!(t.status_cli_secs, 5);
    }

    #[test]
    fn default_auth_no_key() {
        assert!(Config::default().auth.api_key.is_none());
    }

    #[test]
    fn default_mesh_port_value() {
        assert_eq!(Config::default().mesh.port, 9990);
    }

    #[test]
    fn default_cors_has_localhost() {
        let origins = Config::default().cors.allowed_origins;
        assert!(origins.iter().any(|o| o.contains("localhost")));
    }

    #[test]
    fn load_or_default_returns_defaults_when_no_file() {
        let dir = TempDir::new().unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.proxy.port, 8080);
    }

    #[test]
    fn metrics_follows_auth_unless_told_otherwise() {
        let unset = MetricsConfig::default();
        assert!(
            unset.requires_auth(true),
            "a node that requires a key for /v1/* must not serve key names openly"
        );
        assert!(
            !unset.requires_auth(false),
            "an open API means /metrics is not the odd one out; do not break scrapers"
        );
        assert!(!unset.is_explicit_opt_out(true));
    }

    #[test]
    fn metrics_can_be_opened_or_closed_against_the_auth_default() {
        let open = MetricsConfig {
            require_auth: Some(false),
        };
        assert!(!open.requires_auth(true), "an explicit opt-out must hold");
        assert!(
            open.is_explicit_opt_out(true),
            "opting out on an authenticated node is the case worth announcing"
        );
        assert!(
            !open.is_explicit_opt_out(false),
            "there is nothing to opt out of when nothing is authenticated"
        );

        let closed = MetricsConfig {
            require_auth: Some(true),
        };
        assert!(
            closed.requires_auth(false),
            "a node may protect metrics without protecting the rest of the API"
        );
    }

    #[test]
    fn requiring_metrics_auth_without_keys_is_refused_not_ignored() {
        // With no keys the auth layer admits every caller, so this setting
        // would read as protection and provide none. It is the exact shape of
        // silent no-op the rest of this config refuses.
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("infermesh.toml"),
            "[metrics]\nrequire_auth = true\n",
        )
        .unwrap();
        assert!(matches!(
            Config::load(dir.path()),
            Err(ConfigError::MetricsAuthWithoutKeys { .. })
        ));

        // An empty secret is a typo, not a key, so it does not satisfy it
        // either.
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("infermesh.toml"),
            "[metrics]\nrequire_auth = true\n\n[auth]\napi_key = \"\"\n",
        )
        .unwrap();
        assert!(matches!(
            Config::load(dir.path()),
            Err(ConfigError::MetricsAuthWithoutKeys { .. })
        ));

        // With a real key it loads.
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("infermesh.toml"),
            "[metrics]\nrequire_auth = true\n\n[auth]\napi_key = \"s3cret\"\n",
        )
        .unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert!(cfg.metrics.requires_auth(cfg.auth.has_any_key()));
    }

    #[test]
    fn metrics_require_auth_is_read_from_the_config_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("infermesh.toml"),
            "[metrics]\nrequire_auth = false\n",
        )
        .unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.metrics.require_auth, Some(false));

        // A config predating the section leaves it unset, not false.
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("infermesh.toml"), "[proxy]\nport = 9000\n").unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.metrics.require_auth, None);
    }

    #[test]
    fn malformed_config_fails_closed_instead_of_reverting_to_defaults() {
        let dir = TempDir::new().unwrap();
        // A genuine syntax error must NOT silently drop the operator's auth.
        std::fs::write(
            dir.path().join("infermesh.toml"),
            "this is not = valid = toml",
        )
        .unwrap();
        let result = Config::load(dir.path());
        assert!(matches!(result, Err(ConfigError::Parse { .. })));
    }

    #[test]
    fn partial_config_missing_proxy_and_ollama_keeps_auth_key() {
        // A config that sets [auth] but omits [proxy]/[ollama] must merge over
        // defaults (preserving the api_key), not be rejected wholesale.
        let dir = TempDir::new().unwrap();
        let toml = "[auth]\napi_key = \"secret123\"\n";
        std::fs::write(dir.path().join("infermesh.toml"), toml).unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.auth.api_key.as_deref(), Some("secret123"));
        // The omitted sections fall back to defaults.
        assert_eq!(cfg.proxy.port, 8080);
        assert_eq!(cfg.ollama.url, "http://localhost:11434");
    }

    #[test]
    fn partial_proxy_section_merges_missing_fields() {
        // [proxy] present but missing `host` should default the host, not fail.
        let dir = TempDir::new().unwrap();
        let toml = "[proxy]\nport = 9999\n";
        std::fs::write(dir.path().join("infermesh.toml"), toml).unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.proxy.port, 9999);
        assert_eq!(cfg.proxy.host, "127.0.0.1");
    }

    #[test]
    fn empty_config_file_is_all_defaults() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("infermesh.toml"), "").unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.proxy.port, 8080);
        assert!(cfg.auth.api_key.is_none());
    }

    #[test]
    fn from_toml_overrides_defaults() {
        let dir = TempDir::new().unwrap();
        let toml =
            "[proxy]\nhost = \"0.0.0.0\"\nport = 9999\n\n[ollama]\nurl = \"http://remote:11434\"\n";
        std::fs::write(dir.path().join("infermesh.toml"), toml).unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.proxy.host, "0.0.0.0");
        assert_eq!(cfg.proxy.port, 9999);
        assert_eq!(cfg.ollama.url, "http://remote:11434");
    }

    #[test]
    fn from_toml_with_timeout_overrides() {
        let dir = TempDir::new().unwrap();
        let toml = "[proxy]\nhost = \"127.0.0.1\"\nport = 8080\n\n[ollama]\nurl = \"http://localhost:11434\"\n\n[timeouts]\nollama_request_secs = 60\npeer_connect_secs = 5\nstatus_cli_secs = 3\n";
        std::fs::write(dir.path().join("infermesh.toml"), toml).unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.timeouts.ollama_request_secs, 60);
        assert_eq!(cfg.timeouts.peer_connect_secs, 5);
        assert_eq!(cfg.timeouts.status_cli_secs, 3);
    }

    #[test]
    fn from_toml_with_auth_key() {
        let dir = TempDir::new().unwrap();
        let toml = "[proxy]\nhost = \"127.0.0.1\"\nport = 8080\n\n[ollama]\nurl = \"http://localhost:11434\"\n\n[auth]\napi_key = \"secret123\"\n";
        std::fs::write(dir.path().join("infermesh.toml"), toml).unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.auth.api_key.as_deref(), Some("secret123"));
    }

    #[test]
    fn from_toml_with_cors_origins() {
        let dir = TempDir::new().unwrap();
        let toml = "[proxy]\nhost = \"127.0.0.1\"\nport = 8080\n\n[ollama]\nurl = \"http://localhost:11434\"\n\n[cors]\nallowed_origins = [\"https://myapp.example.com\"]\n";
        std::fs::write(dir.path().join("infermesh.toml"), toml).unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.cors.allowed_origins, vec!["https://myapp.example.com"]);
    }

    #[test]
    fn from_toml_with_mesh_port() {
        let dir = TempDir::new().unwrap();
        let toml = "[proxy]\nhost = \"127.0.0.1\"\nport = 8080\n\n[ollama]\nurl = \"http://localhost:11434\"\n\n[mesh]\nport = 19990\n";
        std::fs::write(dir.path().join("infermesh.toml"), toml).unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.mesh.port, 19990);
    }

    #[test]
    fn default_routing_weights() {
        let r = RoutingConfig::default();
        assert_eq!(r.active_request_penalty_ms, 200);
        assert_eq!(r.lifetime_failure_weight, 1000);
        assert_eq!(r.recent_failure_penalty_ms, 500);
    }

    #[test]
    fn from_toml_with_routing_weights() {
        let dir = TempDir::new().unwrap();
        let toml = "[proxy]\nhost = \"127.0.0.1\"\nport = 8080\n\n[ollama]\nurl = \"http://localhost:11434\"\n\n[mesh]\nport = 9990\n[mesh.routing]\nactive_request_penalty_ms = 50\nlifetime_failure_weight = 2000\nrecent_failure_penalty_ms = 100\n";
        std::fs::write(dir.path().join("infermesh.toml"), toml).unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.mesh.routing.active_request_penalty_ms, 50);
        assert_eq!(cfg.mesh.routing.lifetime_failure_weight, 2000);
        assert_eq!(cfg.mesh.routing.recent_failure_penalty_ms, 100);
    }

    #[test]
    fn default_backend_is_ollama_with_ollama_url() {
        let cfg = Config::default();
        assert_eq!(cfg.backend.kind, "ollama");
        // resolved_url for the ollama kind falls back to [ollama].url
        let resolved = cfg.backend.resolved_url(&cfg.ollama);
        assert_eq!(resolved, "http://localhost:11434");
    }

    #[test]
    fn backend_openai_default_url_is_vllm_port() {
        let bc = BackendConfig {
            kind: "openai".to_string(),
            url: None,
            api_key: None,
        };
        let ollama = OllamaConfig {
            url: "http://localhost:11434".to_string(),
        };
        assert_eq!(bc.resolved_url(&ollama), "http://localhost:8000");
    }

    #[test]
    fn backend_explicit_url_wins() {
        let bc = BackendConfig {
            kind: "openai".to_string(),
            url: Some("http://10.0.0.5:9999/".to_string()),
            api_key: None,
        };
        let ollama = OllamaConfig {
            url: "http://localhost:11434".to_string(),
        };
        // The trailing slash is stripped to match how URLs are joined.
        assert_eq!(bc.resolved_url(&ollama), "http://10.0.0.5:9999");
    }

    #[test]
    fn unrecognized_backend_kind_fails_closed() {
        // A typo'd or unsupported kind must stop the daemon, not silently route
        // inference to an ollama backend.
        let dir = TempDir::new().unwrap();
        let toml = "[backend]\nkind = \"vllm\"\n";
        std::fs::write(dir.path().join("infermesh.toml"), toml).unwrap();
        let result = Config::load(dir.path());
        assert!(matches!(
            result,
            Err(ConfigError::UnknownBackendKind { ref kind, .. }) if kind == "vllm"
        ));
    }

    #[test]
    fn known_backend_kinds_load() {
        for kind in KNOWN_BACKEND_KINDS {
            let dir = TempDir::new().unwrap();
            let toml = format!("[backend]\nkind = \"{kind}\"\n");
            std::fs::write(dir.path().join("infermesh.toml"), toml).unwrap();
            let cfg = Config::load(dir.path())
                .unwrap_or_else(|e| panic!("kind {kind:?} should load: {e}"));
            assert_eq!(cfg.backend.kind, kind);
        }
    }

    #[test]
    fn from_toml_with_backend_openai() {
        let dir = TempDir::new().unwrap();
        let toml = "[proxy]\nhost = \"127.0.0.1\"\nport = 8080\n\n[ollama]\nurl = \"http://localhost:11434\"\n\n[backend]\nkind = \"openai\"\nurl = \"http://localhost:8000\"\napi_key = \"sk-test\"\n";
        std::fs::write(dir.path().join("infermesh.toml"), toml).unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.backend.kind, "openai");
        assert_eq!(cfg.backend.url.as_deref(), Some("http://localhost:8000"));
        assert_eq!(cfg.backend.api_key.as_deref(), Some("sk-test"));
    }

    #[test]
    fn named_key_without_a_scope_is_inference_only() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("infermesh.toml"),
            "[[auth.keys]]\nname = \"alice\"\nkey = \"sk-alice\"\n",
        )
        .unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.auth.keys[0].resolved_scope(), Ok(KeyScope::Inference));
    }

    #[test]
    fn named_key_can_be_granted_admin() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("infermesh.toml"),
            "[[auth.keys]]\nname = \"ops\"\nkey = \"sk-ops\"\nscope = \"admin\"\n",
        )
        .unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        assert_eq!(cfg.auth.keys[0].resolved_scope(), Ok(KeyScope::Admin));
    }

    #[test]
    fn unknown_key_scope_is_refused_and_names_the_key() {
        // "Admin" is the instructive case: a capitalization slip must not be
        // read as either privilege level.
        for bad in ["Admin", "root", "", "inference "] {
            let dir = TempDir::new().unwrap();
            std::fs::write(
                dir.path().join("infermesh.toml"),
                format!("[[auth.keys]]\nname = \"ops\"\nkey = \"sk-ops\"\nscope = \"{bad}\"\n"),
            )
            .unwrap();
            let err = Config::load(dir.path()).expect_err("an unknown scope must not load");
            assert!(
                matches!(&err, ConfigError::UnknownKeyScope { name, scope, .. }
                    if name == "ops" && scope == bad),
                "scope {bad:?} gave {err:?}"
            );
            assert!(err.to_string().contains("\"ops\""), "{err}");
        }
    }

    #[test]
    fn non_string_key_scope_is_a_parse_error() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("infermesh.toml"),
            "[[auth.keys]]\nname = \"ops\"\nkey = \"sk-ops\"\nscope = true\n",
        )
        .unwrap();
        assert!(matches!(
            Config::load(dir.path()),
            Err(ConfigError::Parse { .. })
        ));
    }
}
