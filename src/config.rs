use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    /// Interface and port to bind to (default: 127.0.0.1:9100; set to Tailscale IP in production).
    pub bind_addr: String,
    /// Secret Bearer token required on all API requests.
    pub token: String,
    /// Root directory where managed project/service Docker Compose stacks live.
    pub apps_dir: String,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:9100".to_string(),
            token: String::new(),
            apps_dir: "/opt/apps".to_string(),
        }
    }
}

pub fn default_config_path() -> PathBuf {
    if let Ok(custom) = std::env::var("VPS_AGENT_CONFIG") {
        return PathBuf::from(custom);
    }
    PathBuf::from("/opt/vps-agent/config.toml")
}

pub fn load_config(path: &Path) -> Result<AgentConfig, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read config at {}: {e}", path.display()))?;
    let cfg: AgentConfig = toml::from_str(&raw)
        .map_err(|e| format!("Invalid TOML in {}: {e}", path.display()))?;

    let bind = cfg.bind_addr.trim();
    if bind.starts_with("0.0.0.0:") || bind.starts_with("[::]:") || bind.starts_with("*:") {
        return Err(format!(
            "Refusing to bind to wildcard address '{bind}'. Bind to the VPS Tailscale IP (e.g. 100.x.y.z:9100) or 127.0.0.1:9100."
        ));
    }

    let token = cfg.token.trim();
    if token.is_empty() {
        return Err("config.toml must define a non-empty `token`".to_string());
    }
    if token.starts_with("CHANGE_ME") || token.len() < 24 {
        return Err(
            "config.toml `token` is insecure: replace the placeholder with a random token at least 24 characters long."
                .to_string(),
        );
    }

    Ok(cfg)
}
