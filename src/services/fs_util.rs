use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::auth::is_valid_slug;

use super::types::ServiceMeta;

pub fn stack_dir(apps_dir: &str, project: &str, service: &str) -> Result<PathBuf, String> {
    if !is_valid_slug(project) {
        return Err(format!("Invalid project slug: '{project}'"));
    }
    if !is_valid_slug(service) {
        return Err(format!("Invalid service slug: '{service}'"));
    }
    Ok(Path::new(apps_dir).join(project).join(service))
}

pub fn container_name(project: &str, service: &str) -> String {
    format!("dp-{project}-{service}")
}

pub fn write_private_file(path: &Path, content: &str) -> Result<(), String> {
    fs::write(path, content).map_err(|e| format!("Failed to write '{}': {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("Failed to set 0600 on '{}': {e}", path.display()))?;
    }
    Ok(())
}

/// Ensures a temporary 0600 env file exists only for the duration of `docker run`
/// inside systemd's `PrivateTmp=true` namespace, then deletes it on drop.
pub struct TempEnvFile {
    pub path: PathBuf,
}

impl TempEnvFile {
    pub fn create(env_vars: &[String]) -> Result<Self, String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "devpanel_env_{}_{}.tmp",
            std::process::id(),
            nanos
        ));
        let mut content = String::new();
        for pair in env_vars {
            let trimmed = pair.trim();
            if trimmed.is_empty() || !trimmed.contains('=') {
                continue;
            }
            // Strip CR/LF so one entry cannot inject extra env lines.
            let clean = trimmed.replace(['\r', '\n'], "");
            content.push_str(&clean);
            content.push('\n');
        }
        write_private_file(&path, &content)?;
        Ok(Self { path })
    }
}

impl Drop for TempEnvFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn read_meta(dir: &Path) -> Option<ServiceMeta> {
    let path = dir.join("meta.json");
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<ServiceMeta>(&raw).ok()
}

pub fn write_meta(dir: &Path, meta: &ServiceMeta) -> Result<(), String> {
    let json = serde_json::to_string_pretty(meta)
        .map_err(|e| format!("Failed to serialize service metadata: {e}"))?;
    write_private_file(&dir.join("meta.json"), &json)
}
