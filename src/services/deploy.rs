use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::docker::{
    container_status, ensure_network, inspect_container_env, run_docker_with_stdin,
    run_docker_with_timeout,
};
use super::fs_util::{read_meta, stack_dir, write_meta, TempEnvFile};
use super::types::{DeployRequest, DeploymentRecord, ServiceMeta, MAX_DEPLOY_HISTORY};

fn record_deployment(
    meta: &mut ServiceMeta,
    commit: &str,
    image: &str,
    status: &str,
    duration_ms: u64,
    error: &str,
) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let short_err = if error.chars().count() > 280 {
        let truncated: String = error.chars().take(280).collect();
        format!("{truncated}...")
    } else {
        error.to_string()
    };
    meta.deployments.insert(
        0,
        DeploymentRecord {
            ts,
            commit: commit.to_string(),
            image: image.to_string(),
            status: status.to_string(),
            duration_ms,
            error: short_err.clone(),
        },
    );
    meta.deployments.truncate(MAX_DEPLOY_HISTORY);
    let key = format!("{}/{}", meta.project, meta.service);
    crate::db::record_deployment(&key, ts, commit, image, status, duration_ms, &short_err);
}

fn http_health_ok(ip: &str, port: u16, path: &str) -> bool {
    let Ok(addr) = format!("{ip}:{port}").parse::<SocketAddr>() else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(2)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req_path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let req = format!("GET {req_path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 256];
    let Ok(n) = stream.read(&mut buf) else {
        return false;
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    head.lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .map(|code| (200..400).contains(&code))
        .unwrap_or(false)
}

/// Zero-downtime Blue/Green deploy:
/// 1. Temporarily logs into ghcr.io (if credentials provided via stdin), pulls new image, logs out.
/// 2. Inherits active `Env` in RAM from the currently running container.
/// 3. Starts standby slot without touching the live container.
/// 4. Health-checks for up to 30s; rolls back & returns crash logs on failure.
/// 5. Drains old container for 3s, updates `meta.json`, prunes dangling images.
pub fn deploy_service(
    apps_dir: &str,
    project: &str,
    service: &str,
    req: &DeployRequest,
) -> Result<serde_json::Value, String> {
    let dir = stack_dir(apps_dir, project, service)?;
    let mut meta = read_meta(&dir).ok_or_else(|| {
        format!("Service '{project}/{service}' not found (register it in DevPanel first).")
    })?;
    if matches!(meta.kind.as_str(), "postgres" | "valkey" | "database" | "redis") {
        return Err(format!(
            "'{project}/{service}' is a stateful database container ({}) and cannot be Blue/Green swapped.",
            meta.kind
        ));
    }
    let started = Instant::now();

    let new_image = req.image.trim();
    if new_image.is_empty() || new_image.starts_with('-') {
        return Err(format!("Invalid image reference: '{new_image}'"));
    }

    // Pull image using ephemeral credentials inside isolated DOCKER_CONFIG.
    if !req.registry_user.trim().is_empty() && !req.registry_token.trim().is_empty() {
        if let Err(err) = run_docker_with_stdin(
            &["login", "ghcr.io", "-u", req.registry_user.trim(), "--password-stdin"],
            req.registry_token.trim(),
            Duration::from_secs(30),
        ) {
            let msg = format!("GHCR login failed: {err}");
            meta.last_error = msg.clone();
            record_deployment(&mut meta, &req.commit, new_image, "failed", started.elapsed().as_millis() as u64, &msg);
            let _ = write_meta(&dir, &meta);
            return Err(msg);
        }
        let pull_res = run_docker_with_timeout(&["pull", new_image], Duration::from_secs(180));
        let _ = run_docker_with_timeout(&["logout", "ghcr.io"], Duration::from_secs(15));
        if let Err(e) = pull_res {
            let msg = format!("Failed to pull '{new_image}': {e}");
            meta.last_error = msg.clone();
            record_deployment(&mut meta, &req.commit, new_image, "failed", started.elapsed().as_millis() as u64, &msg);
            let _ = write_meta(&dir, &meta);
            return Err(msg);
        }
    } else if let Err(e) = run_docker_with_timeout(&["pull", new_image], Duration::from_secs(180)) {
        let msg = format!("Failed to pull '{new_image}': {e}");
        meta.last_error = msg.clone();
        record_deployment(&mut meta, &req.commit, new_image, "failed", started.elapsed().as_millis() as u64, &msg);
        let _ = write_meta(&dir, &meta);
        return Err(msg);
    }

    let old_slot = meta.active_slot.clone();
    let new_slot = if old_slot == "blue" { "green" } else { "blue" };
    let old_container = meta.container_name.clone();
    let standby_container = format!("dp-{project}-{service}-{new_slot}");

    // Prefer pending_env (pushed from DevPanel for first deploy or updated via Sync Env).
    // Otherwise carry over active Env in RAM from the running container so auto-deploys
    // never lose secrets when the laptop is closed.
    let inherited_env = if !meta.pending_env.is_empty() {
        meta.pending_env.clone()
    } else {
        inspect_container_env(&old_container).unwrap_or_default()
    };
    let health_path = if !req.health_path.trim().is_empty() {
        req.health_path.trim().to_string()
    } else if !meta.health_path.trim().is_empty() {
        meta.health_path.clone()
    } else {
        "/health".to_string()
    };

    ensure_network(&meta.network)?;
    let _ = run_docker_with_timeout(&["rm", "-f", &standby_container], Duration::from_secs(20));

    let env_file = TempEnvFile::create(&inherited_env)?;
    let mut args: Vec<String> = vec![
        "run".to_string(),
        "-d".to_string(),
        "--name".to_string(),
        standby_container.clone(),
        "--restart".to_string(),
        "unless-stopped".to_string(),
        "--network".to_string(),
        meta.network.clone(),
    ];
    if meta.cpu_limit > 0.0 {
        args.push("--cpus".to_string());
        args.push(format!("{:.2}", meta.cpu_limit));
    }
    if meta.ram_limit_mb >= 16.0 {
        args.push("--memory".to_string());
        args.push(format!("{}m", meta.ram_limit_mb.round() as u64));
    }
    if !inherited_env.is_empty() {
        args.push("--env-file".to_string());
        args.push(env_file.path.to_string_lossy().to_string());
    }
    args.push(new_image.to_string());

    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    run_docker_with_timeout(&arg_refs, Duration::from_secs(60))
        .map_err(|e| format!("Failed to start standby container '{standby_container}': {e}"))?;

    // Health check loop (up to 30 seconds).
    let mut healthy = false;
    let mut stable_ticks = 0u8;
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        let status = container_status(&standby_container);
        if status != "running" {
            let crash_logs = run_docker_with_timeout(
                &["logs", "--tail", "50", &standby_container],
                Duration::from_secs(10),
            )
            .unwrap_or_default();
            let _ = run_docker_with_timeout(&["rm", "-f", &standby_container], Duration::from_secs(20));
            let msg = format!(
                "Deploy aborted — standby '{standby_container}' exited ({status}). Active container untouched.\n{crash_logs}"
            );
            meta.last_error = msg.clone();
            record_deployment(&mut meta, &req.commit, new_image, "failed", started.elapsed().as_millis() as u64, &msg);
            let _ = write_meta(&dir, &meta);
            return Err(msg);
        }

        if meta.container_port > 0 {
            let ip = run_docker_with_timeout(
                &[
                    "inspect",
                    "--format",
                    "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
                    &standby_container,
                ],
                Duration::from_secs(10),
            )
            .unwrap_or_default();
            let ip = ip.trim();
            if !ip.is_empty() && http_health_ok(ip, meta.container_port, &health_path) {
                healthy = true;
                break;
            }
        } else {
            stable_ticks += 1;
            if stable_ticks >= 3 {
                healthy = true;
                break;
            }
        }
        thread::sleep(Duration::from_secs(1));
    }

    if !healthy {
        let crash_logs = run_docker_with_timeout(
            &["logs", "--tail", "50", &standby_container],
            Duration::from_secs(10),
        )
        .unwrap_or_default();
        let _ = run_docker_with_timeout(&["rm", "-f", &standby_container], Duration::from_secs(20));
        let msg = format!(
            "Deploy aborted — health check timed out after 30s on '{health_path}'. Active container untouched.\n{crash_logs}"
        );
        meta.last_error = msg.clone();
        record_deployment(&mut meta, &req.commit, new_image, "failed", started.elapsed().as_millis() as u64, &msg);
        let _ = write_meta(&dir, &meta);
        return Err(msg);
    }

    // Drain old container for 3s, then swap metadata and remove old slot.
    let previous_image = meta.image.clone();
    meta.previous_image = previous_image.clone();
    meta.image = new_image.to_string();
    meta.active_slot = new_slot.to_string();
    meta.health_path = health_path;
    meta.container_name = standby_container.clone();
    meta.last_error.clear();
    meta.pending_env.clear();
    record_deployment(
        &mut meta,
        &req.commit,
        new_image,
        "success",
        started.elapsed().as_millis() as u64,
        "",
    );
    write_meta(&dir, &meta)?;

    // Give the healthy new slot the stable internal DNS alias `<service>` so other
    // containers (e.g. `liveservice` -> `backend:50052`) keep working across every
    // Blue/Green swap without the standby intercepting traffic during startup.
    let _ = run_docker_with_timeout(
        &["network", "disconnect", &meta.network, &standby_container],
        Duration::from_secs(15),
    );
    let _ = run_docker_with_timeout(
        &[
            "network",
            "connect",
            "--alias",
            &meta.service,
            &meta.network,
            &standby_container,
        ],
        Duration::from_secs(15),
    );

    // Always attach the healthy new slot to `proxy` so domain changes never need a restart.
    if ensure_network(super::ingress::PROXY_NETWORK).is_ok() {
        let _ = run_docker_with_timeout(
            &["network", "connect", super::ingress::PROXY_NETWORK, &standby_container],
            Duration::from_secs(15),
        );
    }

    // Zero-downtime hot-reload: atomically switch Traefik's dynamic route file to the new slot.
    let domains = meta.effective_domains();
    if !domains.is_empty() {
        let _ = super::ingress::write_dynamic_route(
            &meta.project,
            &meta.service,
            &domains,
            &standby_container,
            meta.container_port,
        );
    }

    if old_container != standby_container {
        thread::sleep(Duration::from_secs(3));
        let _ = run_docker_with_timeout(&["rm", "-f", &old_container], Duration::from_secs(30));
    }
    let _ = run_docker_with_timeout(&["image", "prune", "-f"], Duration::from_secs(30));

    Ok(serde_json::json!({
        "ok": true,
        "slot": new_slot,
        "container": standby_container,
        "image": new_image,
        "previous_image": previous_image,
        "commit": req.commit,
    }))
}

pub fn rollback_service(
    apps_dir: &str,
    project: &str,
    service: &str,
) -> Result<serde_json::Value, String> {
    let dir = stack_dir(apps_dir, project, service)?;
    let meta = read_meta(&dir).ok_or_else(|| format!("Service '{project}/{service}' not found."))?;
    if meta.previous_image.trim().is_empty() {
        return Err("No previous image recorded to roll back to.".to_string());
    }
    deploy_service(
        apps_dir,
        project,
        service,
        &DeployRequest {
            image: meta.previous_image,
            commit: "rollback".to_string(),
            registry_user: String::new(),
            registry_token: String::new(),
            health_path: meta.health_path,
        },
    )
}
