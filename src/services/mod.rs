mod deploy;
mod docker;
mod fs_util;
mod types;

use std::fs;
use std::path::Path;
use std::time::Duration;

pub use deploy::{deploy_service, rollback_service};
pub use types::{CreateServiceRequest, DeployRequest, ServiceMeta, ServiceSummary, SyncEnvRequest, INTERNAL_NETWORK};

use docker::{
    compose_status, container_status, run_compose, run_compose_with_timeout,
    run_docker_with_timeout, run_managed_container,
};
use fs_util::{container_name, read_meta, stack_dir, write_meta, write_private_file};
use types::default_health_path;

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
            let svc_name = svc_entry.file_name().to_string_lossy().to_string();

            if let Some(meta) = read_meta(&svc_path) {
                let raw_status = container_status(&meta.container_name);
                let status = if !meta.last_error.is_empty() && raw_status != "running" {
                    "failed".to_string()
                } else if raw_status == "stopped" && meta.active_slot.is_empty() {
                    "incomplete".to_string()
                } else {
                    raw_status
                };
                out.push(ServiceSummary {
                    project: proj_name.clone(),
                    service: svc_name,
                    compose_path: svc_path.join("meta.json").display().to_string(),
                    status,
                    kind: meta.kind,
                    image: meta.image,
                    cpu_limit: meta.cpu_limit,
                    ram_limit_mb: meta.ram_limit_mb,
                    last_error: meta.last_error,
                    repo_full: meta.repo_full,
                });
                continue;
            }

            let compose_file = svc_path.join("docker-compose.yml");
            if compose_file.is_file() {
                let status = compose_status(&compose_file);
                out.push(ServiceSummary {
                    project: proj_name.clone(),
                    service: svc_name,
                    compose_path: compose_file.display().to_string(),
                    status,
                    kind: "app".to_string(),
                    image: String::new(),
                    cpu_limit: 0.0,
                    ram_limit_mb: 0.0,
                    last_error: String::new(),
                    repo_full: String::new(),
                });
            }
        }
    }
    Ok(out)
}

pub fn create_service(apps_dir: &str, req: &CreateServiceRequest) -> Result<ServiceSummary, String> {
    let dir = stack_dir(apps_dir, &req.project, &req.service)?;
    let existed = dir.exists();
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create stack dir '{}': {e}", dir.display()))?;

    // Preferred path: direct container runner with in-memory env injection.
    if !req.image.trim().is_empty() {
        let cname = container_name(&req.project, &req.service);
        let mut merged_env = req.env_vars.clone();
        if merged_env.is_empty() && !req.env_content.trim().is_empty() {
            for line in req.env_content.lines() {
                let t = line.trim();
                if !t.is_empty() && !t.starts_with('#') && t.contains('=') {
                    merged_env.push(t.to_string());
                }
            }
        }
        let meta = ServiceMeta {
            project: req.project.clone(),
            service: req.service.clone(),
            kind: req.kind.clone(),
            image: req.image.trim().to_string(),
            container_name: cname.clone(),
            cpu_limit: req.cpu_limit.max(0.0),
            ram_limit_mb: req.ram_limit_mb.max(0.0),
            host_port: req.host_port,
            container_port: req.container_port,
            network: INTERNAL_NETWORK.to_string(),
            health_path: default_health_path(),
            active_slot: String::new(),
            previous_image: String::new(),
            last_error: String::new(),
            repo_full: req.repo_full.trim().to_string(),
            pending_env: if req.start {
                Vec::new()
            } else {
                merged_env.clone()
            },
        };
        if let Err(err) = write_meta(&dir, &meta) {
            if !existed {
                let _ = fs::remove_dir_all(&dir);
            }
            return Err(err);
        }

        if req.start {
            if let Err(err) = run_managed_container(&meta, &merged_env) {
                if !existed {
                    let _ = run_docker_with_timeout(&["rm", "-f", &cname], Duration::from_secs(20));
                    let _ = fs::remove_dir_all(&dir);
                }
                return Err(err);
            }
        }

        let status = container_status(&cname);
        return Ok(ServiceSummary {
            project: req.project.clone(),
            service: req.service.clone(),
            compose_path: dir.join("meta.json").display().to_string(),
            status: if !req.start && status == "stopped" {
                "incomplete".to_string()
            } else {
                status
            },
            kind: meta.kind,
            image: meta.image,
            cpu_limit: meta.cpu_limit,
            ram_limit_mb: meta.ram_limit_mb,
            last_error: String::new(),
            repo_full: meta.repo_full,
        });
    }

    // Legacy Docker Compose mode
    if req.compose_yaml.trim().is_empty() {
        if !existed {
            let _ = fs::remove_dir_all(&dir);
        }
        return Err("Provide either `image` or `compose_yaml`.".to_string());
    }

    let compose_file = dir.join("docker-compose.yml");
    if let Err(err) = write_private_file(&compose_file, &req.compose_yaml) {
        if !existed {
            let _ = fs::remove_dir_all(&dir);
        }
        return Err(err);
    }

    if !req.env_content.trim().is_empty() {
        let env_file = dir.join(".env");
        if let Err(err) = write_private_file(&env_file, &req.env_content) {
            if !existed {
                let _ = fs::remove_dir_all(&dir);
            }
            return Err(err);
        }
    }

    if req.start {
        if let Err(err) =
            run_compose_with_timeout(&compose_file, &["up", "-d"], Duration::from_secs(180))
        {
            if !existed {
                let _ = run_compose_with_timeout(
                    &compose_file,
                    &["down", "--remove-orphans"],
                    Duration::from_secs(30),
                );
                let _ = fs::remove_dir_all(&dir);
            }
            return Err(err);
        }
    }

    let status = compose_status(&compose_file);
    Ok(ServiceSummary {
        project: req.project.clone(),
        service: req.service.clone(),
        compose_path: compose_file.display().to_string(),
        status,
        kind: "app".to_string(),
        image: String::new(),
        cpu_limit: 0.0,
        ram_limit_mb: 0.0,
        last_error: String::new(),
        repo_full: String::new(),
    })
}

/// Replaces the running container's environment variables in memory (zero plaintext `.env` on disk)
/// and restarts it with the exact same image, network, ports, and CPU/RAM limits.
pub fn sync_service_env(
    apps_dir: &str,
    project: &str,
    service: &str,
    req: &SyncEnvRequest,
) -> Result<String, String> {
    let dir = stack_dir(apps_dir, project, service)?;
    let mut meta = read_meta(&dir).ok_or_else(|| {
        format!("Service '{project}/{service}' is not managed by the container runner.")
    })?;
    if container_status(&meta.container_name) == "running" {
        run_managed_container(&meta, &req.env_vars)?;
        meta.pending_env.clear();
        let _ = write_meta(&dir, &meta);
        Ok(format!(
            "Synced {} env var(s) and restarted '{}'.",
            req.env_vars.len(),
            meta.container_name
        ))
    } else {
        // Container not live yet (e.g. awaiting first GitHub Actions deploy or previous deploy failed).
        // Save as pending_env so the next deploy picks them up automatically.
        meta.pending_env = req.env_vars.clone();
        write_meta(&dir, &meta)?;
        Ok(format!(
            "Saved {} env var(s) for next deploy of '{project}/{service}'.",
            req.env_vars.len()
        ))
    }
}

pub fn start_service(apps_dir: &str, project: &str, service: &str) -> Result<String, String> {
    let dir = stack_dir(apps_dir, project, service)?;
    if let Some(meta) = read_meta(&dir) {
        return run_docker_with_timeout(&["start", &meta.container_name], Duration::from_secs(30));
    }
    let compose_file = dir.join("docker-compose.yml");
    if !compose_file.is_file() {
        return Err(format!("Service '{project}/{service}' not found"));
    }
    run_compose(&compose_file, &["up", "-d"])
}

pub fn stop_service(apps_dir: &str, project: &str, service: &str) -> Result<String, String> {
    let dir = stack_dir(apps_dir, project, service)?;
    if let Some(meta) = read_meta(&dir) {
        return run_docker_with_timeout(&["stop", &meta.container_name], Duration::from_secs(30));
    }
    let compose_file = dir.join("docker-compose.yml");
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
    if let Some(meta) = read_meta(&dir) {
        let _ = run_docker_with_timeout(&["rm", "-f", &meta.container_name], Duration::from_secs(30));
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
    let dir = stack_dir(apps_dir, project, service)?;
    let tail_arg = tail.clamp(1, 2000).to_string();
    if let Some(meta) = read_meta(&dir) {
        return run_docker_with_timeout(
            &["logs", "--tail", &tail_arg, &meta.container_name],
            Duration::from_secs(30),
        );
    }
    let compose_file = dir.join("docker-compose.yml");
    if !compose_file.is_file() {
        return Err(format!("Service '{project}/{service}' not found"));
    }
    run_compose(&compose_file, &["logs", "--no-color", "--tail", &tail_arg])
}
