use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::docker::{container_status, ensure_network, run_docker_with_timeout};
use super::fs_util::{container_name, read_meta, stack_dir, write_meta, TempEnvFile};
use super::types::{
    CreatePostgresRequest, DatabaseMeta, ServiceMeta, ServiceSummary, INTERNAL_NETWORK,
};

const URL_SAFE_CHARSET: &[u8] =
    b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789_-";

/// Generates a URL-safe password (`A-Za-z0-9_-` only) so copied `postgresql://` URIs
/// never break URL parsing in `pgx`, `sqlx`, or pgAdmin.
pub(super) fn generate_url_safe_password(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            let _ = f.read_exact(&mut bytes);
        }
    }
    if bytes.iter().all(|&b| b == 0) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut seed = (nanos as u64) ^ (std::process::id() as u64).wrapping_mul(0x9E3779B97F4A7C15);
        for b in &mut bytes {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            *b = (seed >> 32) as u8;
        }
    }
    bytes
        .into_iter()
        .map(|b| URL_SAFE_CHARSET[(b as usize) % URL_SAFE_CHARSET.len()] as char)
        .collect()
}

pub(super) fn is_url_safe_password(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_valid_pg_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    s.len() <= 63 && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(super) fn extract_bind_ip(bind_addr: &str) -> String {
    bind_addr
        .trim()
        .parse::<SocketAddr>()
        .map(|s| s.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

/// Picks the first unused host port starting at 5432 by inspecting managed `meta.json` files.
fn pick_available_pg_port(apps_dir: &str) -> u16 {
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
    let mut port = 5432u16;
    while used.contains(&port) && port < 5532 {
        port += 1;
    }
    port
}

/// Computes safe Postgres memory tuning flags based on container RAM limit (in MB).
fn pg_memory_tuning(ram_limit_mb: f32) -> (u64, u64) {
    let ram = if ram_limit_mb >= 128.0 {
        ram_limit_mb
    } else {
        1024.0
    };
    let shared_buffers = (ram * 0.25).round().clamp(64.0, 4096.0) as u64;
    let effective_cache = (ram * 0.75).round().clamp(128.0, 12288.0) as u64;
    (shared_buffers, effective_cache)
}

/// Creates a single persistent PostgreSQL container (`dp-<project>-<db>`) with:
/// - Named volume `dp-<project>-<db>-data` mounted at `/var/lib/postgresql` (PG 18/19 layout)
/// - Port bound strictly to the VPS Tailscale IP (`<ts_ip>:<port>:5432`)
/// - Attached to `INTERNAL_NETWORK` with stable alias `<db>` for private app access
/// - URL-safe credentials (`A-Za-z0-9_-` only) and `sslmode=disable` (WireGuard encrypted)
pub fn create_postgres_database(
    apps_dir: &str,
    bind_addr: &str,
    req: &CreatePostgresRequest,
) -> Result<ServiceSummary, String> {
    let project = req.project.trim();
    let db_alias = req.name.trim();
    let dir = stack_dir(apps_dir, project, db_alias)?;
    if dir.join("meta.json").exists() {
        return Err(format!("Database '{project}/{db_alias}' already exists."));
    }

    let db_name = if req.db_name.trim().is_empty() {
        "appdb".to_string()
    } else {
        req.db_name.trim().to_string()
    };
    if !is_valid_pg_ident(&db_name) {
        return Err(format!(
            "Invalid database name '{db_name}' (use letters, digits, underscores; start with letter/_)."
        ));
    }

    let db_user = if req.db_user.trim().is_empty() {
        "appuser".to_string()
    } else {
        req.db_user.trim().to_string()
    };
    if !is_valid_pg_ident(&db_user) {
        return Err(format!(
            "Invalid database user '{db_user}' (use letters, digits, underscores; start with letter/_)."
        ));
    }

    let db_password = if req.db_password.trim().is_empty() {
        generate_url_safe_password(28)
    } else {
        let p = req.db_password.trim();
        if !is_url_safe_password(p) {
            return Err(
                "Database password must use URL-safe characters only (A-Z, a-z, 0-9, '_', '-') so connection URIs never break."
                    .to_string(),
            );
        }
        p.to_string()
    };

    let image = if req.image.trim().is_empty() {
        "postgres:19-alpine".to_string()
    } else {
        req.image.trim().to_string()
    };
    if image.starts_with('-') || image.contains(' ') {
        return Err(format!("Invalid Docker image reference: '{image}'"));
    }

    let cpu_limit = if req.cpu_limit > 0.0 {
        req.cpu_limit
    } else {
        0.75
    };
    let ram_limit_mb = if req.ram_limit_mb >= 128.0 {
        req.ram_limit_mb
    } else {
        1024.0
    };
    let disk_limit_gb = if req.disk_limit_gb > 0.0 {
        req.disk_limit_gb
    } else {
        20.0
    };
    let max_connections = if req.max_connections >= 10 {
        req.max_connections
    } else {
        100
    };

    let tailscale_ip = extract_bind_ip(bind_addr);
    let host_port = pick_available_pg_port(apps_dir);
    let cname = container_name(project, db_alias);
    let volume_name = format!("{cname}-data");
    let (shared_buffers_mb, effective_cache_mb) = pg_memory_tuning(ram_limit_mb);

    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create stack dir '{}': {e}", dir.display()))?;

    // Pull image from Docker Hub.
    if let Err(err) = run_docker_with_timeout(&["pull", &image], Duration::from_secs(240)) {
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("Failed to pull '{image}': {err}"));
    }

    if let Err(err) = ensure_network(INTERNAL_NETWORK) {
        let _ = fs::remove_dir_all(&dir);
        return Err(err);
    }

    let env_vars = vec![
        format!("POSTGRES_DB={db_name}"),
        format!("POSTGRES_USER={db_user}"),
        format!("POSTGRES_PASSWORD={db_password}"),
    ];
    let env_file = match TempEnvFile::create(&env_vars) {
        Ok(f) => f,
        Err(err) => {
            let _ = fs::remove_dir_all(&dir);
            return Err(err);
        }
    };

    let _ = run_docker_with_timeout(&["rm", "-f", &cname], Duration::from_secs(20));

    let mem_arg = format!("{}m", ram_limit_mb.round() as u64);
    let cpu_arg = format!("{:.2}", cpu_limit);
    let port_arg = format!("{tailscale_ip}:{host_port}:5432");
    let mount_arg = format!("{volume_name}:/var/lib/postgresql");
    let max_conn_arg = format!("max_connections={max_connections}");
    let shared_buf_arg = format!("shared_buffers={shared_buffers_mb}MB");
    let eff_cache_arg = format!("effective_cache_size={effective_cache_mb}MB");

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
        db_alias,
        "--cpus",
        &cpu_arg,
        "--memory",
        &mem_arg,
        "-p",
        &port_arg,
        "-v",
        &mount_arg,
        "--env-file",
        env_file.path.to_str().unwrap_or(""),
        &image,
        "-c",
        &max_conn_arg,
        "-c",
        &shared_buf_arg,
        "-c",
        &eff_cache_arg,
        "-c",
        "tcp_keepalives_idle=60",
        "-c",
        "tcp_keepalives_interval=15",
        "-c",
        "tcp_keepalives_count=4",
        "-c",
        "idle_in_transaction_session_timeout=60000",
    ];

    if let Err(err) = run_docker_with_timeout(&args, Duration::from_secs(120)) {
        let _ = run_docker_with_timeout(&["rm", "-f", &cname], Duration::from_secs(20));
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("Failed to start Postgres container '{cname}': {err}"));
    }

    let internal_uri =
        format!("postgresql://{db_user}:{db_password}@{db_alias}:5432/{db_name}?sslmode=disable");
    let external_uri = format!(
        "postgresql://{db_user}:{db_password}@{tailscale_ip}:{host_port}/{db_name}?sslmode=disable"
    );

    let db_info = DatabaseMeta {
        engine: "postgres".to_string(),
        host: tailscale_ip,
        internal_host: db_alias.to_string(),
        port: host_port,
        db_name,
        db_user,
        db_password,
        ssl_mode: "disable".to_string(),
        max_connections,
        max_memory_mb: 0,
        maxmemory_policy: String::new(),
        volume_name,
        internal_uri,
        external_uri,
    };

    let meta = ServiceMeta {
        project: project.to_string(),
        service: db_alias.to_string(),
        kind: "postgres".to_string(),
        image: image.clone(),
        container_name: cname.clone(),
        cpu_limit,
        ram_limit_mb,
        disk_limit_gb,
        host_port,
        container_port: 5432,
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
        service: db_alias.to_string(),
        compose_path: dir.join("meta.json").display().to_string(),
        status,
        kind: "postgres".to_string(),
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
