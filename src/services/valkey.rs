use std::fs;
use std::path::Path;
use std::time::Duration;

use super::docker::{container_status, ensure_network, run_docker_with_timeout};
use super::fs_util::{container_name, read_meta, stack_dir, write_meta};
use super::postgres::{extract_bind_ip, generate_url_safe_password, is_url_safe_password};
use super::types::{
    CreateValkeyRequest, DatabaseMeta, ServiceMeta, ServiceSummary, INTERNAL_NETWORK,
};

/// Picks the first unused host port starting at 6379 by inspecting managed `meta.json` files.
fn pick_available_valkey_port(apps_dir: &str) -> u16 {
    let mut used = Vec::new();
    if let Ok(projects) = fs::read_dir(Path::new(apps_dir)) {
        for proj in projects.flatten() {
            let p = proj.path();
            if !p.is_dir() {
                continue;
            }
            if let Ok(svcs) = fs::read_dir(&p) {
                for svc in svcs.flatten() {
                    if let Some(meta) = read_meta(&svc.path()) {
                        if meta.host_port > 0 {
                            used.push(meta.host_port);
                        }
                        if let Some(db) = meta.db_info {
                            if db.port > 0 {
                                used.push(db.port);
                            }
                        }
                    }
                }
            }
        }
    }
    let mut port = 6379u16;
    while used.contains(&port) && port < 6479 {
        port += 1;
    }
    port
}

/// Creates a single persistent Valkey 9 container (`dp-<project>-<name>`) with:
/// - Named volume `dp-<project>-<name>-data` mounted at `/data`
/// - Port bound strictly to the VPS Tailscale IP (`<ts_ip>:<port>:6379`)
/// - Attached to `INTERNAL_NETWORK` with stable alias `<name>` for private app access
/// - Auto-computed `maxmemory` at 75% of RAM limit (headroom for fragmentation & AOF rewrites)
/// - URL-safe password (`A-Za-z0-9_-` only) and `redis://default:<pw>@...` URIs
pub fn create_valkey_database(
    apps_dir: &str,
    bind_addr: &str,
    req: &CreateValkeyRequest,
) -> Result<ServiceSummary, String> {
    let project = req.project.trim();
    let alias = req.name.trim();
    let dir = stack_dir(apps_dir, project, alias)?;
    if dir.join("meta.json").exists() {
        return Err(format!("Database '{project}/{alias}' already exists."));
    }

    let db_password = if req.db_password.trim().is_empty() {
        generate_url_safe_password(28)
    } else {
        let p = req.db_password.trim();
        if !is_url_safe_password(p) {
            return Err(
                "Valkey password must use URL-safe characters only (A-Z, a-z, 0-9, '_', '-') so connection URIs never break."
                    .to_string(),
            );
        }
        p.to_string()
    };

    let image = if req.image.trim().is_empty() {
        "valkey/valkey:9-alpine".to_string()
    } else {
        req.image.trim().to_string()
    };
    if image.starts_with('-') || image.contains(' ') {
        return Err(format!("Invalid Docker image reference: '{image}'"));
    }

    let policy = match req.maxmemory_policy.trim() {
        "noeviction" => "noeviction",
        "allkeys-lru" | "" => "allkeys-lru",
        other => {
            return Err(format!(
                "Unsupported maxmemory policy '{other}' (use 'allkeys-lru' or 'noeviction')."
            ));
        }
    }
    .to_string();

    let cpu_limit = if req.cpu_limit > 0.0 {
        req.cpu_limit
    } else {
        0.25
    };
    let ram_limit_mb = if req.ram_limit_mb >= 64.0 {
        req.ram_limit_mb
    } else {
        256.0
    };
    let disk_limit_gb = if req.disk_limit_gb > 0.0 {
        req.disk_limit_gb
    } else {
        1.0
    };
    let max_memory_mb = (ram_limit_mb * 0.75).round().max(32.0) as u64;

    let tailscale_ip = extract_bind_ip(bind_addr);
    let host_port = pick_available_valkey_port(apps_dir);
    let cname = container_name(project, alias);
    let volume_name = format!("{cname}-data");

    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create stack dir '{}': {e}", dir.display()))?;

    if let Err(err) = run_docker_with_timeout(&["pull", &image], Duration::from_secs(180)) {
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("Failed to pull '{image}': {err}"));
    }

    if let Err(err) = ensure_network(INTERNAL_NETWORK) {
        let _ = fs::remove_dir_all(&dir);
        return Err(err);
    }

    let _ = run_docker_with_timeout(&["rm", "-f", &cname], Duration::from_secs(20));

    let mem_arg = format!("{}m", ram_limit_mb.round() as u64);
    let cpu_arg = format!("{:.2}", cpu_limit);
    let port_arg = format!("{tailscale_ip}:{host_port}:6379");
    let mount_arg = format!("{volume_name}:/data");
    let maxmem_arg = format!("{max_memory_mb}mb");

    let args = vec![
        "run",
        "-d",
        "--name",
        &cname,
        "--restart",
        "unless-stopped",
        "--network",
        INTERNAL_NETWORK,
        "--network-alias",
        alias,
        "--cpus",
        &cpu_arg,
        "--memory",
        &mem_arg,
        "-p",
        &port_arg,
        "-v",
        &mount_arg,
        &image,
        "valkey-server",
        "--requirepass",
        &db_password,
        "--maxmemory",
        &maxmem_arg,
        "--maxmemory-policy",
        &policy,
        "--appendonly",
        "yes",
        "--save",
        "",
    ];

    if let Err(err) = run_docker_with_timeout(&args, Duration::from_secs(120)) {
        let _ = run_docker_with_timeout(&["rm", "-f", &cname], Duration::from_secs(20));
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("Failed to start Valkey container '{cname}': {err}"));
    }

    let internal_uri = format!("redis://default:{db_password}@{alias}:6379/0");
    let external_uri = format!("redis://default:{db_password}@{tailscale_ip}:{host_port}/0");

    let db_info = DatabaseMeta {
        engine: "valkey".to_string(),
        host: tailscale_ip,
        internal_host: alias.to_string(),
        port: host_port,
        db_name: "0".to_string(),
        db_user: "default".to_string(),
        db_password,
        ssl_mode: "Off".to_string(),
        max_connections: 0,
        max_memory_mb,
        maxmemory_policy: policy,
        volume_name,
        internal_uri,
        external_uri,
    };

    let meta = ServiceMeta {
        project: project.to_string(),
        service: alias.to_string(),
        kind: "valkey".to_string(),
        image: image.clone(),
        container_name: cname.clone(),
        cpu_limit,
        ram_limit_mb,
        disk_limit_gb,
        host_port,
        container_port: 6379,
        network: INTERNAL_NETWORK.to_string(),
        health_path: String::new(),
        active_slot: String::new(),
        previous_image: String::new(),
        last_error: String::new(),
        repo_full: String::new(),
        pending_env: Vec::new(),
        deployments: Vec::new(),
        domain: String::new(),
        domains: Vec::new(),
        domain_mode: String::new(),
        db_info: Some(db_info.clone()),
    };

    if let Err(err) = write_meta(&dir, &meta) {
        let _ = run_docker_with_timeout(&["rm", "-f", &cname], Duration::from_secs(20));
        let _ = fs::remove_dir_all(&dir);
        return Err(err);
    }

    let status = container_status(&cname);
    Ok(ServiceSummary {
        project: project.to_string(),
        service: alias.to_string(),
        compose_path: dir.join("meta.json").display().to_string(),
        status,
        kind: "valkey".to_string(),
        image,
        cpu_limit,
        ram_limit_mb,
        disk_limit_gb,
        disk_used_gb: 0.0,
        last_error: String::new(),
        repo_full: String::new(),
        domain: String::new(),
        domains: Vec::new(),
        db_info: Some(db_info),
    })
}
