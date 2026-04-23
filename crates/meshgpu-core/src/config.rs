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
