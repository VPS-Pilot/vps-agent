mod deploy;
mod docker;
mod fs_util;
mod ingress;
mod postgres;
mod stats;
mod types;
mod valkey;

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub use deploy::{deploy_service, rollback_service};
pub use postgres::create_postgres_database;
pub use stats::ServiceStatsResponse;
pub use types::{
    CreatePostgresRequest, CreateServiceRequest, CreateValkeyRequest, DeployRequest,
    DeploymentRecord, ServiceMeta, ServiceSummary, SetDomainRequest, SyncEnvRequest,
    UpdateSettingsRequest, INTERNAL_NETWORK,
};
pub use valkey::create_valkey_database;

/// Reads a Docker named volume's on-disk usage via `du -sb`, cached for 10 minutes
/// so frequent polls never hammer the SSD.
fn read_volume_disk_gb(volume_name: &str) -> f32 {
    if volume_name.trim().is_empty()
        || !volume_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return 0.0;
    }
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, f32)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(map) = cache.lock() {
        if let Some((ts, val)) = map.get(volume_name) {
            if ts.elapsed() < Duration::from_secs(600) {
                return *val;
            }
        }
    }
    let path = format!("/var/lib/docker/volumes/{volume_name}/_data");
    let gb = std::process::Command::new("du")
        .args(["-sb", &path])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let s = String::from_utf8_lossy(&o.stdout);
            s.split_whitespace().next()?.parse::<u64>().ok()
        })
        .map(|bytes| (bytes as f64 / 1_073_741_824.0) as f32)
        .unwrap_or(0.0);
    if let Ok(mut map) = cache.lock() {
        map.insert(volume_name.to_string(), (Instant::now(), gb));
    }
    gb
}

use docker::{
    compose_status, container_status, ensure_network, inspect_container_env, run_compose,
    run_compose_with_timeout, run_docker_with_timeout, run_managed_container,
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
                let is_db = matches!(meta.kind.as_str(), "postgres" | "valkey" | "database" | "redis");
                let status = if !meta.last_error.is_empty() && raw_status != "running" {
                    "failed".to_string()
                } else if raw_status == "stopped" && meta.active_slot.is_empty() && !is_db {
                    "incomplete".to_string()
                } else {
                    raw_status
                };
                let disk_used_gb = meta
                    .db_info
                    .as_ref()
                    .map(|d| read_volume_disk_gb(&d.volume_name))
                    .unwrap_or(0.0);
                let domains = meta.effective_domains();
                out.push(ServiceSummary {
                    project: proj_name.clone(),
                    service: svc_name,
                    compose_path: svc_path.join("meta.json").display().to_string(),
                    status,
                    kind: meta.kind,
                    image: meta.image,
                    cpu_limit: meta.cpu_limit,
                    ram_limit_mb: meta.ram_limit_mb,
                    disk_limit_gb: meta.disk_limit_gb,
                    disk_used_gb,
                    last_error: meta.last_error,
                    repo_full: meta.repo_full,
                    domain: domains.first().cloned().unwrap_or_default(),
                    domains,
                    db_info: meta.db_info,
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
                    disk_limit_gb: 0.0,
                    disk_used_gb: 0.0,
                    last_error: String::new(),
                    repo_full: String::new(),
                    domain: String::new(),
                    domains: Vec::new(),
                    db_info: None,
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
        let normalized_domain = req
            .domain
            .trim()
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_lowercase();
        let has_domain = !normalized_domain.is_empty();
        if has_domain {
            if !normalized_domain.contains('.') || normalized_domain.contains(' ') {
                if !existed {
                    let _ = fs::remove_dir_all(&dir);
                }
                return Err(format!("Invalid domain '{normalized_domain}'"));
            }
            if req.start {
                if let Err(err) = ingress::ensure_traefik("", &normalized_domain) {
                    if !existed {
                        let _ = fs::remove_dir_all(&dir);
                    }
                    return Err(err);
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
            disk_limit_gb: req.disk_limit_gb.max(0.0),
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
            deployments: Vec::new(),
            domain: normalized_domain.clone(),
            domains: if has_domain {
                vec![normalized_domain]
            } else {
                Vec::new()
            },
            domain_mode: if has_domain {
                "custom".to_string()
            } else {
                String::new()
            },
            db_info: None,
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
            disk_limit_gb: meta.disk_limit_gb,
            disk_used_gb: 0.0,
            last_error: String::new(),
            repo_full: meta.repo_full,
            domain: meta.domain,
            domains: meta.domains,
            db_info: None,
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
        disk_limit_gb: 0.0,
        disk_used_gb: 0.0,
        last_error: String::new(),
        repo_full: String::new(),
        domain: String::new(),
        domains: Vec::new(),
        db_info: None,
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
    let _ = ingress::remove_dynamic_route(project, service);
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
    since: Option<u64>,
    until: Option<u64>,
) -> Result<String, String> {
    let dir = stack_dir(apps_dir, project, service)?;
    let tail_arg = tail.clamp(1, 500).to_string();
    let since_arg = since.map(|ts| ts.to_string());
    let until_arg = until.map(|ts| ts.to_string());
    if let Some(meta) = read_meta(&dir) {
        let mut args = vec!["logs", "--timestamps", "--tail", tail_arg.as_str()];
        if let Some(s) = since_arg.as_deref() {
            args.push("--since");
            args.push(s);
        }
        if let Some(u) = until_arg.as_deref() {
            args.push("--until");
            args.push(u);
        }
        args.push(&meta.container_name);
        return run_docker_with_timeout(&args, Duration::from_secs(30));
    }
    let compose_file = dir.join("docker-compose.yml");
    if !compose_file.is_file() {
        return Err(format!("Service '{project}/{service}' not found"));
    }
    let mut args = vec!["logs", "--no-color", "--timestamps", "--tail", tail_arg.as_str()];
    if let Some(s) = since_arg.as_deref() {
        args.push("--since");
        args.push(s);
    }
    if let Some(u) = until_arg.as_deref() {
        args.push("--until");
        args.push(u);
    }
    run_compose(&compose_file, &args)
}

/// Returns the capped last 15 deployment records (prefers SQLite, falls back to `meta.json`).
pub fn list_deployments(
    apps_dir: &str,
    project: &str,
    service: &str,
) -> Result<Vec<DeploymentRecord>, String> {
    let dir = stack_dir(apps_dir, project, service)?;
    let meta = read_meta(&dir)
        .ok_or_else(|| format!("Service '{project}/{service}' not found."))?;
    let key = format!("{project}/{service}");
    if let Some(rows) = crate::db::query_deployments(&key) {
        if !rows.is_empty() {
            return Ok(rows);
        }
    }
    Ok(meta.deployments)
}

/// Returns environment variable KEY NAMES ONLY (never plaintext secret values over HTTP).
pub fn list_service_env_keys(
    apps_dir: &str,
    project: &str,
    service: &str,
) -> Result<(Vec<String>, &'static str), String> {
    let dir = stack_dir(apps_dir, project, service)?;
    let meta = read_meta(&dir)
        .ok_or_else(|| format!("Service '{project}/{service}' not found."))?;
    let extract_keys = |entries: &[String]| -> Vec<String> {
        let mut keys: Vec<String> = entries
            .iter()
            .filter_map(|e| e.split_once('=').map(|(k, _)| k.trim().to_string()))
            .filter(|k| !k.is_empty())
            .collect();
        keys.sort();
        keys.dedup();
        keys
    };
    if let Ok(env_vars) = inspect_container_env(&meta.container_name) {
        let keys = extract_keys(&env_vars);
        if !keys.is_empty() {
            return Ok((keys, "container"));
        }
    }
    if !meta.pending_env.is_empty() {
        return Ok((extract_keys(&meta.pending_env), "pending"));
    }
    Ok((Vec::new(), "none"))
}

/// Updates service settings in `meta.json` and applies live CPU/RAM limits via `docker update`.
pub fn update_service_settings(
    apps_dir: &str,
    project: &str,
    service: &str,
    req: &UpdateSettingsRequest,
) -> Result<ServiceSummary, String> {
    let dir = stack_dir(apps_dir, project, service)?;
    let mut meta = read_meta(&dir)
        .ok_or_else(|| format!("Service '{project}/{service}' not found."))?;

    let mut update_resources = false;
    if let Some(cpu) = req.cpu_limit {
        meta.cpu_limit = cpu.max(0.0);
        update_resources = true;
    }
    if let Some(ram) = req.ram_limit_mb {
        meta.ram_limit_mb = ram.max(0.0);
        update_resources = true;
    }
    if let Some(disk) = req.disk_limit_gb {
        meta.disk_limit_gb = disk.max(0.0);
    }
    if let Some(hp) = &req.health_path {
        let t = hp.trim();
        if !t.is_empty() {
            meta.health_path = t.to_string();
        }
    }
    if let Some(p) = req.host_port {
        meta.host_port = p;
    }
    if let Some(p) = req.container_port {
        meta.container_port = p;
    }
    if let Some(r) = &req.repo_full {
        meta.repo_full = r.trim().to_string();
    }

    write_meta(&dir, &meta)?;

    if update_resources && container_status(&meta.container_name) == "running" {
        let mut args: Vec<String> = vec!["update".to_string()];
        if meta.cpu_limit > 0.0 {
            args.push("--cpus".to_string());
            args.push(format!("{:.2}", meta.cpu_limit));
        }
        if meta.ram_limit_mb >= 16.0 {
            let mem = format!("{}m", meta.ram_limit_mb.round() as u64);
            args.push("--memory".to_string());
            args.push(mem.clone());
            args.push("--memory-swap".to_string());
            args.push(mem);
        }
        if args.len() > 1 {
            args.push(meta.container_name.clone());
            let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
            let _ = run_docker_with_timeout(&refs, Duration::from_secs(15));
        }
    }

    let disk_used_gb = meta
        .db_info
        .as_ref()
        .map(|d| read_volume_disk_gb(&d.volume_name))
        .unwrap_or(0.0);
    let status = container_status(&meta.container_name);
    let domains = meta.effective_domains();
    Ok(ServiceSummary {
        project: meta.project,
        service: meta.service,
        compose_path: dir.join("meta.json").display().to_string(),
        status,
        kind: meta.kind,
        image: meta.image,
        cpu_limit: meta.cpu_limit,
        ram_limit_mb: meta.ram_limit_mb,
        disk_limit_gb: meta.disk_limit_gb,
        disk_used_gb,
        last_error: meta.last_error,
        repo_full: meta.repo_full,
        domain: domains.first().cloned().unwrap_or_default(),
        domains,
        db_info: meta.db_info,
    })
}

/// Lazily enables Traefik dynamic-file HTTPS for a service (zero container restart!).
/// Supports:
/// - `mode == "auto"`: zero-DNS `<service>-<project>.<dashed-ip>.sslip.io` (or `.nip.io` fallback).
/// - `mode == "custom"` (or legacy `"direct"`): pre-flight DNS check against VPS public IPv4.
pub fn set_service_domain(
    apps_dir: &str,
    project: &str,
    service: &str,
    req: &SetDomainRequest,
) -> Result<serde_json::Value, String> {
    let dir = stack_dir(apps_dir, project, service)?;
    let mut meta = read_meta(&dir)
        .ok_or_else(|| format!("Service '{project}/{service}' not found."))?;

    let raw_mode = req.mode.trim().to_lowercase();
    let mode = if raw_mode.is_empty() {
        if req.domain.trim().is_empty() {
            "auto"
        } else {
            "custom"
        }
    } else if raw_mode == "direct" {
        "custom"
    } else {
        raw_mode.as_str()
    };

    let target_port = if req.port > 0 {
        req.port
    } else if meta.container_port > 0 {
        meta.container_port
    } else {
        8080
    };

    let public_ip = if !req.public_ip.trim().is_empty() {
        Some(req.public_ip.trim().to_string())
    } else {
        ingress::detect_public_ipv4()
    };

    let domain = if mode == "auto" {
        let candidate = ingress::normalize_domain(&req.domain);
        if !candidate.is_empty() {
            ingress::validate_domain(&candidate)?;
            candidate
        } else {
            let ip = public_ip.as_deref().ok_or_else(|| {
                "Could not detect VPS public IPv4 automatically. Pass `public_ip` or configure it in DevPanel.".to_string()
            })?;
            ingress::build_auto_domain(project, service, ip, &req.suffix)?
        }
    } else {
        let custom = ingress::normalize_domain(&req.domain);
        ingress::validate_domain(&custom)?;
        if let Some(ip) = public_ip.as_deref() {
            ingress::verify_domain_dns(&custom, ip)?;
        }
        custom
    };

    ingress::ensure_traefik(&req.email, &domain)?;

    // Attach active container to `proxy` network without restarting it.
    let _ = ensure_network(ingress::PROXY_NETWORK);
    if container_status(&meta.container_name) == "running" {
        let _ = run_docker_with_timeout(
            &["network", "connect", ingress::PROXY_NETWORK, &meta.container_name],
            Duration::from_secs(15),
        );
    }

    // Add domain (idempotently) to this service's domain list and write dynamic route file.
    let mut domains = meta.effective_domains();
    if !domains.contains(&domain) {
        domains.push(domain.clone());
    }
    ingress::write_dynamic_route(project, service, &domains, &meta.container_name, target_port)?;

    meta.set_domains(domains.clone());
    meta.domain_mode = mode.to_string();
    meta.container_port = target_port;
    write_meta(&dir, &meta)?;

    let url = format!("https://{domain}");
    Ok(serde_json::json!({
        "ok": true,
        "domain": meta.domain,
        "domains": domains,
        "added": domain,
        "url": url,
        "mode": mode,
        "port": target_port,
        "status": container_status(&meta.container_name),
    }))
}

/// Removes a single domain (`?domain=...`) or all domains (if omitted) from a service.
/// Atomically updates or deletes `/opt/infra/dynamic/<project>-<service>.yml` with zero restarts.
pub fn clear_service_domain(
    apps_dir: &str,
    project: &str,
    service: &str,
    target_domain: Option<&str>,
) -> Result<serde_json::Value, String> {
    let dir = stack_dir(apps_dir, project, service)?;
    let mut meta = read_meta(&dir)
        .ok_or_else(|| format!("Service '{project}/{service}' not found."))?;

    let remaining = if let Some(raw) = target_domain.map(str::trim).filter(|s| !s.is_empty()) {
        let needle = ingress::normalize_domain(raw);
        let mut list = meta.effective_domains();
        list.retain(|d| d != &needle);
        list
    } else {
        Vec::new()
    };

    if remaining.is_empty() {
        ingress::remove_dynamic_route(project, service)?;
        meta.domain_mode.clear();
    } else {
        let target_port = if meta.container_port > 0 {
            meta.container_port
        } else {
            8080
        };
        ingress::write_dynamic_route(
            project,
            service,
            &remaining,
            &meta.container_name,
            target_port,
        )?;
    }

    meta.set_domains(remaining.clone());
    write_meta(&dir, &meta)?;

    let primary = meta.domain.clone();
    let url = if primary.is_empty() {
        String::new()
    } else {
        format!("https://{primary}")
    };
    Ok(serde_json::json!({
        "ok": true,
        "domain": primary,
        "domains": remaining,
        "url": url,
        "status": container_status(&meta.container_name),
    }))
}

/// Returns lightweight cgroup v2 + `/proc/<pid>/net/dev` metrics + ring buffer history.
pub fn service_stats(
    apps_dir: &str,
    project: &str,
    service: &str,
) -> Result<ServiceStatsResponse, String> {
    let dir = stack_dir(apps_dir, project, service)?;
    let meta = read_meta(&dir)
        .ok_or_else(|| format!("Service '{project}/{service}' not found."))?;
    let key = format!("{project}/{service}");
    let disk_used_gb = meta
        .db_info
        .as_ref()
        .map(|d| read_volume_disk_gb(&d.volume_name))
        .unwrap_or(0.0);
    Ok(stats::read_service_stats(&key, &meta.container_name, disk_used_gb))
}
