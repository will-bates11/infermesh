use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Deserialize)]
pub struct Config {
    pub proxy: ProxyConfig,
    pub ollama: OllamaConfig,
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
}
