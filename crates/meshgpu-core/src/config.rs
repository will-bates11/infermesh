use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Deserialize)]
pub struct Config {
    pub proxy: ProxyConfig,
    pub ollama: OllamaConfig,
    #[serde(default)]
    pub timeouts: TimeoutsConfig,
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
            timeouts: TimeoutsConfig::default(),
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
}
