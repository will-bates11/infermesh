use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Deserialize)]
pub struct Config {
    pub proxy: ProxyConfig,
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
}

#[derive(Debug, Deserialize)]
pub struct ProxyConfig {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Deserialize)]
pub struct OllamaConfig {
    pub url: String,
}

/// Inference-backend configuration.
///
/// Decoupled from [`OllamaConfig`] so a daemon can point at any
/// OpenAI-compatible server (vLLM, llama.cpp's `llama-server`,
/// mlx-lm.server, LiteLLM, LM Studio, etc.) without renaming
/// `[ollama]` for everyone with an existing config file.
///
/// When `[backend]` is omitted, MeshGPU behaves as before: it talks
/// Ollama protocol at the URL from `[ollama]`. When `[backend]` is
/// present, its values take precedence.
#[derive(Debug, Deserialize, Clone)]
pub struct BackendConfig {
    /// Backend kind. One of:
    ///   * `"ollama"` — talk Ollama's native /api/* endpoints
    ///   * `"openai"` — talk any OpenAI-compatible server (default for `[backend]`)
    ///   * `"auto"`   — probe known ports and pick the first that responds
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
            // ollama or any unknown kind we don't recognize yet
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
    /// Timeout for the `meshgpu status` CLI request in seconds.
    #[serde(default = "default_status_cli_secs")]
    pub status_cli_secs: u64,
}

/// Optional API key authentication for the HTTP proxy.
#[derive(Debug, Deserialize, Default)]
pub struct AuthConfig {
    /// If set, all /v1/* requests must include `Authorization: Bearer <api_key>`.
    pub api_key: Option<String>,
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

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            active_request_penalty_ms: default_active_request_penalty(),
            lifetime_failure_weight: default_lifetime_failure_weight(),
            recent_failure_penalty_ms: default_recent_failure_penalty(),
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

impl Default for TimeoutsConfig {
    fn default() -> Self {
        Self {
            ollama_request_secs: default_ollama_request_secs(),
            peer_connect_secs: default_peer_connect_secs(),
            status_cli_secs: default_status_cli_secs(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            proxy: ProxyConfig {
                host: "127.0.0.1".to_string(),
                port: 8080,
            },
            ollama: OllamaConfig {
                url: "http://localhost:11434".to_string(),
            },
            backend: BackendConfig::default(),
            timeouts: TimeoutsConfig::default(),
            auth: AuthConfig::default(),
            cors: CorsConfig::default(),
            mesh: MeshConfig::default(),
        }
    }
}

impl Config {
    /// Load from meshgpu.toml in the given directory, falling back to defaults if absent.
    pub fn load_or_default(data_dir: &Path) -> Self {
        let path = data_dir.join("meshgpu.toml");
        match std::fs::read_to_string(&path) {
            Ok(content) => toml::from_str(&content).unwrap_or_else(|e| {
                eprintln!("Warning: Failed to parse {}: {e}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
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
        let cfg = Config::load_or_default(dir.path());
        assert_eq!(cfg.proxy.port, 8080);
    }

    #[test]
    fn from_toml_overrides_defaults() {
        let dir = TempDir::new().unwrap();
        let toml =
            "[proxy]\nhost = \"0.0.0.0\"\nport = 9999\n\n[ollama]\nurl = \"http://remote:11434\"\n";
        std::fs::write(dir.path().join("meshgpu.toml"), toml).unwrap();
        let cfg = Config::load_or_default(dir.path());
        assert_eq!(cfg.proxy.host, "0.0.0.0");
        assert_eq!(cfg.proxy.port, 9999);
        assert_eq!(cfg.ollama.url, "http://remote:11434");
    }

    #[test]
    fn from_toml_with_timeout_overrides() {
        let dir = TempDir::new().unwrap();
        let toml = "[proxy]\nhost = \"127.0.0.1\"\nport = 8080\n\n[ollama]\nurl = \"http://localhost:11434\"\n\n[timeouts]\nollama_request_secs = 60\npeer_connect_secs = 5\nstatus_cli_secs = 3\n";
        std::fs::write(dir.path().join("meshgpu.toml"), toml).unwrap();
        let cfg = Config::load_or_default(dir.path());
        assert_eq!(cfg.timeouts.ollama_request_secs, 60);
        assert_eq!(cfg.timeouts.peer_connect_secs, 5);
        assert_eq!(cfg.timeouts.status_cli_secs, 3);
    }

    #[test]
    fn from_toml_with_auth_key() {
        let dir = TempDir::new().unwrap();
        let toml = "[proxy]\nhost = \"127.0.0.1\"\nport = 8080\n\n[ollama]\nurl = \"http://localhost:11434\"\n\n[auth]\napi_key = \"secret123\"\n";
        std::fs::write(dir.path().join("meshgpu.toml"), toml).unwrap();
        let cfg = Config::load_or_default(dir.path());
        assert_eq!(cfg.auth.api_key.as_deref(), Some("secret123"));
    }

    #[test]
    fn from_toml_with_cors_origins() {
        let dir = TempDir::new().unwrap();
        let toml = "[proxy]\nhost = \"127.0.0.1\"\nport = 8080\n\n[ollama]\nurl = \"http://localhost:11434\"\n\n[cors]\nallowed_origins = [\"https://myapp.example.com\"]\n";
        std::fs::write(dir.path().join("meshgpu.toml"), toml).unwrap();
        let cfg = Config::load_or_default(dir.path());
        assert_eq!(cfg.cors.allowed_origins, vec!["https://myapp.example.com"]);
    }

    #[test]
    fn from_toml_with_mesh_port() {
        let dir = TempDir::new().unwrap();
        let toml = "[proxy]\nhost = \"127.0.0.1\"\nport = 8080\n\n[ollama]\nurl = \"http://localhost:11434\"\n\n[mesh]\nport = 19990\n";
        std::fs::write(dir.path().join("meshgpu.toml"), toml).unwrap();
        let cfg = Config::load_or_default(dir.path());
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
        std::fs::write(dir.path().join("meshgpu.toml"), toml).unwrap();
        let cfg = Config::load_or_default(dir.path());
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
    fn from_toml_with_backend_openai() {
        let dir = TempDir::new().unwrap();
        let toml = "[proxy]\nhost = \"127.0.0.1\"\nport = 8080\n\n[ollama]\nurl = \"http://localhost:11434\"\n\n[backend]\nkind = \"openai\"\nurl = \"http://localhost:8000\"\napi_key = \"sk-test\"\n";
        std::fs::write(dir.path().join("meshgpu.toml"), toml).unwrap();
        let cfg = Config::load_or_default(dir.path());
        assert_eq!(cfg.backend.kind, "openai");
        assert_eq!(cfg.backend.url.as_deref(), Some("http://localhost:8000"));
        assert_eq!(cfg.backend.api_key.as_deref(), Some("sk-test"));
    }
}
