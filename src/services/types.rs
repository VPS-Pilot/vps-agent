use serde::{Deserialize, Serialize};

pub const INTERNAL_NETWORK: &str = "devpanel-internal";
pub const MAX_DEPLOY_HISTORY: usize = 15;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentRecord {
    pub ts: u64,
    #[serde(default)]
    pub commit: String,
    #[serde(default)]
    pub image: String,
    pub status: String, // "success" | "failed"
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseMeta {
    pub engine: String,        // "postgres" | "valkey"
    pub host: String,          // Tailscale IP (external host)
    pub internal_host: String, // <db> network alias on devpanel-internal
    pub port: u16,             // Tailscale-bound host port (5432, 6379, ...)
    #[serde(default)]
    pub db_name: String,
    pub db_user: String,
    pub db_password: String,   // URL-safe A-Za-z0-9_- only
    pub ssl_mode: String,      // "disable" | "Off"
    #[serde(default)]
    pub max_connections: u32,
    #[serde(default)]
    pub max_memory_mb: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub maxmemory_policy: String,
    pub volume_name: String,   // dp-<project>-<db>-data
    pub internal_uri: String,
    pub external_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceMeta {
    pub project: String,
    pub service: String,
    #[serde(default = "default_kind")]
    pub kind: String, // "app" | "postgres" | "database"
    pub image: String,
    pub container_name: String,
    #[serde(default)]
    pub cpu_limit: f32,
    #[serde(default)]
    pub ram_limit_mb: f32,
    #[serde(default)]
    pub disk_limit_gb: f32,
    #[serde(default)]
    pub host_port: u16,
    #[serde(default)]
    pub container_port: u16,
    #[serde(default = "default_network")]
    pub network: String,
    #[serde(default = "default_health_path")]
    pub health_path: String,
    #[serde(default)]
    pub active_slot: String, // "" | "blue" | "green"
    #[serde(default)]
    pub previous_image: String,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub repo_full: String,
    /// Temporary holding area for env vars pushed from DevPanel before the first deploy
    /// succeeds (or when Sync Env runs while no container is live). Cleared once injected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_env: Vec<String>,
    /// Capped last 15 deployment records (ts, commit, image, status, duration_ms, short error).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deployments: Vec<DeploymentRecord>,
    /// Optional public HTTPS domains (served by on-demand Traefik dynamic file provider).
    /// `domain` mirrors the primary (first) entry for backward compatibility.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub domain: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub domain_mode: String, // "" | "auto" | "custom" | "direct"
    /// Connection metadata for managed database containers (e.g. Postgres 19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_info: Option<DatabaseMeta>,
}

impl ServiceMeta {
    pub fn effective_domains(&self) -> Vec<String> {
        if !self.domains.is_empty() {
            let mut out: Vec<String> = Vec::new();
            for d in &self.domains {
                let t = d.trim().to_lowercase();
                if !t.is_empty() && !out.contains(&t) {
                    out.push(t);
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
        let d = self.domain.trim().to_lowercase();
        if d.is_empty() {
            Vec::new()
        } else {
            vec![d]
        }
    }

    pub fn set_domains(&mut self, list: Vec<String>) {
        let mut clean: Vec<String> = Vec::new();
        for d in list {
            let t = d.trim().to_lowercase();
            if !t.is_empty() && !clean.contains(&t) {
                clean.push(t);
            }
        }
        self.domain = clean.first().cloned().unwrap_or_default();
        self.domains = clean;
    }
}

pub fn default_health_path() -> String {
    "/health".to_string()
}

fn default_kind() -> String {
    "app".to_string()
}

fn default_network() -> String {
    INTERNAL_NETWORK.to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeployRequest {
    pub image: String,
    #[serde(default)]
    pub commit: String,
    #[serde(default)]
    pub registry_user: String,
    #[serde(default)]
    pub registry_token: String,
    #[serde(default)]
    pub health_path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceSummary {
    pub project: String,
    pub service: String,
    pub compose_path: String,
    pub status: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub cpu_limit: f32,
    #[serde(default)]
    pub ram_limit_mb: f32,
    #[serde(default)]
    pub disk_limit_gb: f32,
    #[serde(default)]
    pub disk_used_gb: f32,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub repo_full: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_info: Option<DatabaseMeta>,
}

fn default_valkey_image() -> String {
    "valkey/valkey:9-alpine".to_string()
}

fn default_maxmemory_policy() -> String {
    "allkeys-lru".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateValkeyRequest {
    pub project: String,
    pub name: String,
    #[serde(default)]
    pub db_password: String,
    #[serde(default)]
    pub cpu_limit: f32,
    #[serde(default)]
    pub ram_limit_mb: f32,
    #[serde(default)]
    pub disk_limit_gb: f32,
    #[serde(default = "default_maxmemory_policy")]
    pub maxmemory_policy: String,
    #[serde(default = "default_valkey_image")]
    pub image: String,
}

fn default_postgres_image() -> String {
    "postgres:19-alpine".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreatePostgresRequest {
    pub project: String,
    pub name: String,
    #[serde(default)]
    pub db_name: String,
    #[serde(default)]
    pub db_user: String,
    #[serde(default)]
    pub db_password: String,
    #[serde(default)]
    pub cpu_limit: f32,
    #[serde(default)]
    pub ram_limit_mb: f32,
    #[serde(default)]
    pub disk_limit_gb: f32,
    #[serde(default)]
    pub max_connections: u32,
    #[serde(default = "default_postgres_image")]
    pub image: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateServiceRequest {
    pub project: String,
    pub service: String,
    /// Direct container runner mode (preferred: zero plaintext .env on /opt/apps/).
    #[serde(default)]
    pub image: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub cpu_limit: f32,
    #[serde(default)]
    pub ram_limit_mb: f32,
    #[serde(default)]
    pub disk_limit_gb: f32,
    #[serde(default)]
    pub host_port: u16,
    #[serde(default)]
    pub container_port: u16,
    /// In-memory `KEY=VALUE` environment variables (injected via PrivateTmp file, deleted immediately).
    #[serde(default)]
    pub env_vars: Vec<String>,
    /// Legacy Docker Compose mode (used if `image` is empty).
    #[serde(default)]
    pub compose_yaml: String,
    #[serde(default)]
    pub env_content: String,
    #[serde(default = "default_true")]
    pub start: bool,
    #[serde(default)]
    pub repo_full: String,
    #[serde(default)]
    pub domain: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SyncEnvRequest {
    #[serde(default)]
    pub env_vars: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateSettingsRequest {
    #[serde(default)]
    pub cpu_limit: Option<f32>,
    #[serde(default)]
    pub ram_limit_mb: Option<f32>,
    #[serde(default)]
    pub disk_limit_gb: Option<f32>,
    #[serde(default)]
    pub health_path: Option<String>,
    #[serde(default)]
    pub host_port: Option<u16>,
    #[serde(default)]
    pub container_port: Option<u16>,
    #[serde(default)]
    pub repo_full: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SetDomainRequest {
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default, alias = "acme_email")]
    pub email: String,
    #[serde(default)]
    pub mode: String, // "auto" | "custom" | "direct"
    #[serde(default)]
    pub suffix: String, // "sslip.io" (default) | "nip.io"
    #[serde(default)]
    pub public_ip: String, // optional override; auto-detected on VPS if empty
}
