use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::auth::is_valid_slug;

#[derive(Debug, Clone, Serialize)]
pub struct ServiceSummary {
    pub project: String,
    pub service: String,
    pub compose_path: String,
    pub status: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateServiceRequest {
    pub project: String,
    pub service: String,
    pub compose_yaml: String,
    #[serde(default)]
    pub env_content: String,
    #[serde(default = "default_true")]
    pub start: bool,
}

fn default_true() -> bool {
    true
}

fn stack_dir(apps_dir: &str, project: &str, service: &str) -> Result<PathBuf, String> {
    if !is_valid_slug(project) {
        return Err(format!("Invalid project slug: '{project}'"));
    }
    if !is_valid_slug(service) {
        return Err(format!("Invalid service slug: '{service}'"));
    }
    Ok(Path::new(apps_dir).join(project).join(service))
}

pub fn list_services(apps_dir: &str) -> Result<Vec<ServiceSummary>, String> {
    let root = Path::new(apps_dir);
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let projects = fs::read_dir(root)
        .map_err(|e| format!("Failed to read apps_dir '{}': {e}", root.display()))?;

    for proj_entry in projects.flatten() {
        let proj_path = proj_entry.path();
        if !proj_path.is_dir() {
            continue;
        }
        let proj_name = proj_entry.file_name().to_string_lossy().to_string();
        let Ok(svcs) = fs::read_dir(&proj_path) else {
            continue;
        };
        for svc_entry in svcs.flatten() {
            let svc_path = svc_entry.path();
            let compose_file = svc_path.join("docker-compose.yml");
            if !compose_file.is_file() {
                continue;
            }
            let svc_name = svc_entry.file_name().to_string_lossy().to_string();
            let status = compose_status(&compose_file);
            out.push(ServiceSummary {
                project: proj_name.clone(),
                service: svc_name,
                compose_path: compose_file.display().to_string(),
                status,
            });
        }
    }
    Ok(out)
}

pub fn create_service(apps_dir: &str, req: &CreateServiceRequest) -> Result<ServiceSummary, String> {
    let dir = stack_dir(apps_dir, &req.project, &req.service)?;
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create stack dir '{}': {e}", dir.display()))?;

    let compose_file = dir.join("docker-compose.yml");
    fs::write(&compose_file, &req.compose_yaml)
        .map_err(|e| format!("Failed to write docker-compose.yml: {e}"))?;

    if !req.env_content.trim().is_empty() {
        let env_file = dir.join(".env");
        fs::write(&env_file, &req.env_content)
            .map_err(|e| format!("Failed to write .env: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(0o600);
            fs::set_permissions(&env_file, perms)
                .map_err(|e| format!("Failed to restrict .env permissions: {e}"))?;
        }
    }

    if req.start {
        run_compose(&compose_file, &["up", "-d"])?;
    }

    let status = compose_status(&compose_file);
    Ok(ServiceSummary {
        project: req.project.clone(),
        service: req.service.clone(),
        compose_path: compose_file.display().to_string(),
        status,
    })
}

pub fn start_service(apps_dir: &str, project: &str, service: &str) -> Result<String, String> {
    let compose_file = stack_dir(apps_dir, project, service)?.join("docker-compose.yml");
    if !compose_file.is_file() {
        return Err(format!("Service '{project}/{service}' not found"));
    }
    run_compose(&compose_file, &["up", "-d"])
}

pub fn stop_service(apps_dir: &str, project: &str, service: &str) -> Result<String, String> {
    let compose_file = stack_dir(apps_dir, project, service)?.join("docker-compose.yml");
    if !compose_file.is_file() {
        return Err(format!("Service '{project}/{service}' not found"));
    }
    run_compose(&compose_file, &["down"])
}

pub fn delete_service(apps_dir: &str, project: &str, service: &str) -> Result<String, String> {
    let dir = stack_dir(apps_dir, project, service)?;
    if !dir.exists() {
        return Err(format!("Service '{project}/{service}' not found"));
    }
    let compose_file = dir.join("docker-compose.yml");
    if compose_file.is_file() {
        let _ = run_compose(&compose_file, &["down", "--remove-orphans"]);
    }
    fs::remove_dir_all(&dir)
        .map_err(|e| format!("Failed to remove stack dir '{}': {e}", dir.display()))?;
    Ok(format!("Deleted '{project}/{service}'"))
}

pub fn service_logs(
    apps_dir: &str,
    project: &str,
    service: &str,
    tail: usize,
) -> Result<String, String> {
    let compose_file = stack_dir(apps_dir, project, service)?.join("docker-compose.yml");
    if !compose_file.is_file() {
        return Err(format!("Service '{project}/{service}' not found"));
    }
    let tail_arg = tail.clamp(1, 2000).to_string();
    run_compose(&compose_file, &["logs", "--no-color", "--tail", &tail_arg])
}

fn run_compose(compose_file: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("docker")
        .arg("compose")
        .arg("-f")
        .arg(compose_file)
        .args(args)
        .output()
        .map_err(|e| format!("Failed to execute docker compose: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if !output.status.success() {
        return Err(if stderr.is_empty() { stdout } else { stderr });
    }
    Ok(if stdout.is_empty() { stderr } else { stdout })
}

fn compose_status(compose_file: &Path) -> String {
    match run_compose(compose_file, &["ps", "--status", "running", "--quiet"]) {
        Ok(out) if !out.trim().is_empty() => "running".to_string(),
        Ok(_) => "stopped".to_string(),
        Err(_) => "unknown".to_string(),
    }
}
