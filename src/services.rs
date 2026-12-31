use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::auth::is_valid_slug;

pub const INTERNAL_NETWORK: &str = "devpanel-internal";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceMeta {
    pub project: String,
    pub service: String,
    #[serde(default = "default_kind")]
    pub kind: String, // "app" | "database"
    pub image: String,
    pub container_name: String,
    #[serde(default)]
    pub cpu_limit: f32,
    #[serde(default)]
    pub ram_limit_mb: f32,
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
}

fn default_health_path() -> String {
    "/health".to_string()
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

fn default_kind() -> String {
    "app".to_string()
}

fn default_network() -> String {
    INTERNAL_NETWORK.to_string()
}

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
}

#[derive(Debug, Clone, Deserialize)]
pub struct SyncEnvRequest {
    #[serde(default)]
    pub env_vars: Vec<String>,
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

fn container_name(project: &str, service: &str) -> String {
    format!("dp-{project}-{service}")
}

fn write_private_file(path: &Path, content: &str) -> Result<(), String> {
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
struct TempEnvFile {
    path: PathBuf,
}

impl TempEnvFile {
    fn create(env_vars: &[String]) -> Result<Self, String> {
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

fn ensure_network(name: &str) -> Result<(), String> {
    if run_docker_with_timeout(&["network", "inspect", name], Duration::from_secs(15)).is_ok() {
        return Ok(());
    }
    run_docker_with_timeout(&["network", "create", name], Duration::from_secs(20))?;
    Ok(())
}

/// Inspects a running container's active `Config.Env` in RAM (used for Blue/Green env carryover).
#[allow(dead_code)]
pub fn inspect_container_env(name: &str) -> Result<Vec<String>, String> {
    let out = run_docker_with_timeout(
        &["inspect", "--format", "{{json .Config.Env}}", name],
        Duration::from_secs(15),
    )?;
    serde_json::from_str::<Vec<String>>(&out)
        .map_err(|e| format!("Failed to parse container env JSON: {e}"))
}

fn read_meta(dir: &Path) -> Option<ServiceMeta> {
    let path = dir.join("meta.json");
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<ServiceMeta>(&raw).ok()
}

fn write_meta(dir: &Path, meta: &ServiceMeta) -> Result<(), String> {
    let json = serde_json::to_string_pretty(meta)
        .map_err(|e| format!("Failed to serialize service metadata: {e}"))?;
    write_private_file(&dir.join("meta.json"), &json)
}

fn container_status(name: &str) -> String {
    match run_docker_with_timeout(
        &["inspect", "--format", "{{.State.Status}}", name],
        Duration::from_secs(10),
    ) {
        Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => "stopped".to_string(),
    }
}

fn run_managed_container(meta: &ServiceMeta, env_vars: &[String]) -> Result<(), String> {
    if meta.image.trim().is_empty() {
        return Err("Container image cannot be empty.".to_string());
    }
    ensure_network(&meta.network)?;

    // Stop/remove any previous container with the same name before recreating.
    let _ = run_docker_with_timeout(&["rm", "-f", &meta.container_name], Duration::from_secs(30));

    let env_file = TempEnvFile::create(env_vars)?;
    let mut args: Vec<String> = vec![
        "run".to_string(),
        "-d".to_string(),
        "--name".to_string(),
        meta.container_name.clone(),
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
    if meta.host_port > 0 && meta.container_port > 0 {
        args.push("-p".to_string());
        args.push(format!("127.0.0.1:{}:{}", meta.host_port, meta.container_port));
    }
    if !env_vars.is_empty() {
        args.push("--env-file".to_string());
        args.push(env_file.path.to_string_lossy().to_string());
    }
    args.push(meta.image.clone());

    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    run_docker_with_timeout(&arg_refs, Duration::from_secs(180))?;
    Ok(())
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
            let svc_name = svc_entry.file_name().to_string_lossy().to_string();

            if let Some(meta) = read_meta(&svc_path) {
                let status = container_status(&meta.container_name);
                out.push(ServiceSummary {
                    project: proj_name.clone(),
                    service: svc_name,
                    compose_path: svc_path.join("meta.json").display().to_string(),
                    status,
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

    // Preferred path: direct container runner with in-memory env injection (no plaintext .env on /opt/apps/).
    if !req.image.trim().is_empty() {
        let cname = container_name(&req.project, &req.service);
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
        };
        if let Err(err) = write_meta(&dir, &meta) {
            if !existed {
                let _ = fs::remove_dir_all(&dir);
            }
            return Err(err);
        }

        if req.start {
            let mut merged_env = req.env_vars.clone();
            if merged_env.is_empty() && !req.env_content.trim().is_empty() {
                for line in req.env_content.lines() {
                    let t = line.trim();
                    if !t.is_empty() && !t.starts_with('#') && t.contains('=') {
                        merged_env.push(t.to_string());
                    }
                }
            }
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
            status,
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
    let meta = read_meta(&dir).ok_or_else(|| {
        format!("Service '{project}/{service}' is not managed by the container runner.")
    })?;
    run_managed_container(&meta, &req.env_vars)?;
    Ok(format!("Synced {} env var(s) and restarted '{}'.", req.env_vars.len(), meta.container_name))
}

fn run_docker_with_stdin(args: &[&str], stdin_data: &str, timeout: Duration) -> Result<String, String> {
    let mut child = Command::new("docker")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to execute docker: {e}"))?;

    if let Some(mut sin) = child.stdin.take() {
        let _ = sin.write_all(stdin_data.as_bytes());
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_thread = thread::spawn(move || match stdout_pipe {
        Some(out) => drain_capped(out, 1024 * 1024),
        None => Vec::new(),
    });
    let stderr_thread = thread::spawn(move || match stderr_pipe {
        Some(err) => drain_capped(err, 1024 * 1024),
        None => Vec::new(),
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    return Err(format!("docker timed out after {}s", timeout.as_secs()));
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Failed while waiting for docker: {e}"));
            }
        }
    };

    let stdout = String::from_utf8_lossy(&stdout_thread.join().unwrap_or_default())
        .trim()
        .to_string();
    let stderr = String::from_utf8_lossy(&stderr_thread.join().unwrap_or_default())
        .trim()
        .to_string();
    if !status.success() {
        return Err(if stderr.is_empty() { stdout } else { stderr });
    }
    Ok(if stdout.is_empty() { stderr } else { stdout })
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

    let new_image = req.image.trim();
    if new_image.is_empty() || new_image.starts_with('-') {
        return Err(format!("Invalid image reference: '{new_image}'"));
    }

    // Pull image using ephemeral credentials (never persisted on the VPS).
    if !req.registry_user.trim().is_empty() && !req.registry_token.trim().is_empty() {
        let login_res = run_docker_with_stdin(
            &["login", "ghcr.io", "-u", req.registry_user.trim(), "--password-stdin"],
            req.registry_token.trim(),
            Duration::from_secs(30),
        );
        if let Err(err) = login_res {
            return Err(format!("GHCR login failed: {err}"));
        }
        let pull_res = run_docker_with_timeout(&["pull", new_image], Duration::from_secs(180));
        let _ = run_docker_with_timeout(&["logout", "ghcr.io"], Duration::from_secs(15));
        pull_res.map_err(|e| format!("Failed to pull '{new_image}': {e}"))?;
    } else {
        run_docker_with_timeout(&["pull", new_image], Duration::from_secs(180))
            .map_err(|e| format!("Failed to pull '{new_image}': {e}"))?;
    }

    let old_slot = meta.active_slot.clone();
    let new_slot = if old_slot == "blue" { "green" } else { "blue" };
    let old_container = meta.container_name.clone();
    let standby_container = format!("dp-{project}-{service}-{new_slot}");

    // Carry over active Env in RAM so auto-deploys never lose secrets when laptop is closed.
    let inherited_env = inspect_container_env(&old_container).unwrap_or_default();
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
            return Err(format!(
                "Deploy aborted — standby '{standby_container}' exited ({status}). Active container untouched.\n{crash_logs}"
            ));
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
        return Err(format!(
            "Deploy aborted — health check timed out after 30s on '{health_path}'. Active container untouched.\n{crash_logs}"
        ));
    }

    // Drain old container for 3s, then swap metadata and remove old slot.
    let previous_image = meta.image.clone();
    meta.previous_image = previous_image.clone();
    meta.image = new_image.to_string();
    meta.active_slot = new_slot.to_string();
    meta.health_path = health_path;
    meta.container_name = standby_container.clone();
    write_meta(&dir, &meta)?;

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

fn run_compose(compose_file: &Path, args: &[&str]) -> Result<String, String> {
    run_compose_with_timeout(compose_file, args, Duration::from_secs(60))
}

fn run_compose_with_timeout(
    compose_file: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<String, String> {
    let mut full_args: Vec<&str> = vec!["compose", "-f"];
    let file_str = compose_file.to_string_lossy();
    full_args.push(&file_str);
    full_args.extend_from_slice(args);
    run_docker_with_timeout(&full_args, timeout)
}

fn drain_capped<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = (&mut reader).take(cap as u64).read_to_end(&mut buf);
    let _ = std::io::copy(&mut reader, &mut std::io::sink());
    buf
}

fn run_docker_with_timeout(args: &[&str], timeout: Duration) -> Result<String, String> {
    const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
    let mut child = Command::new("docker")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to execute docker: {e}"))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_thread = thread::spawn(move || match stdout_pipe {
        Some(out) => drain_capped(out, MAX_OUTPUT_BYTES),
        None => Vec::new(),
    });
    let stderr_thread = thread::spawn(move || match stderr_pipe {
        Some(err) => drain_capped(err, MAX_OUTPUT_BYTES),
        None => Vec::new(),
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    return Err(format!("docker timed out after {}s", timeout.as_secs()));
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Failed while waiting for docker: {e}"));
            }
        }
    };

    let stdout_buf = stdout_thread.join().unwrap_or_default();
    let stderr_buf = stderr_thread.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_buf).trim().to_string();
    let stderr = String::from_utf8_lossy(&stderr_buf).trim().to_string();

    if !status.success() {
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
