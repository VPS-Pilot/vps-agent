use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use super::docker::{container_status, ensure_network, run_compose_with_timeout};

pub const PROXY_NETWORK: &str = "proxy";
const INFRA_DIR: &str = "/opt/infra";

/// Returns the Docker labels that expose a container via Traefik Direct HTTPS (Let's Encrypt).
pub fn traefik_labels(router_name: &str, domain: &str, port: u16) -> Vec<String> {
    let safe_router = router_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect::<String>()
        .to_lowercase();
    let target_port = if port > 0 { port } else { 8080 };
    vec![
        "--label".to_string(),
        "traefik.enable=true".to_string(),
        "--label".to_string(),
        format!("traefik.http.routers.{safe_router}.rule=Host(`{domain}`)"),
        "--label".to_string(),
        format!("traefik.http.routers.{safe_router}.entrypoints=websecure"),
        "--label".to_string(),
        format!("traefik.http.routers.{safe_router}.tls.certresolver=le"),
        "--label".to_string(),
        format!("traefik.http.services.{safe_router}.loadbalancer.server.port={target_port}"),
    ]
}

fn run_ufw_allow(port: &str) {
    // Try direct first (root), fall back to passwordless sudo if running as `deploy`.
    let spec = format!("{port}/tcp");
    let ok = Command::new("ufw")
        .args(["allow", &spec])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok {
        let _ = Command::new("sudo")
            .args(["-n", "/usr/sbin/ufw", "allow", &spec])
            .output();
    }
}

/// Lazily bootstraps Traefik + `proxy` network + `ufw 80/443` only when the first service
/// enables a public domain. Subsequent calls return immediately in <1ms.
pub fn ensure_traefik(email: &str, domain: &str) -> Result<(), String> {
    ensure_network(PROXY_NETWORK)?;

    if container_status("traefik") == "running" {
        return Ok(());
    }

    run_ufw_allow("80");
    run_ufw_allow("443");

    let infra_path = Path::new(INFRA_DIR);
    fs::create_dir_all(infra_path).map_err(|e| {
        format!(
            "Failed to create '{INFRA_DIR}': {e}. Ensure '{INFRA_DIR}' exists, is owned by the agent user, and is listed in ReadWritePaths in vps-agent.service."
        )
    })?;

    let acme_path = infra_path.join("acme.json");
    if !acme_path.exists() {
        fs::write(&acme_path, "").map_err(|e| format!("Failed to create acme.json: {e}"))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&acme_path, fs::Permissions::from_mode(0o600));
    }

    let acme_email = if !email.trim().is_empty() {
        email.trim().to_string()
    } else {
        format!("admin@{domain}")
    };

    let compose_path = infra_path.join("docker-compose.yml");
    if !compose_path.exists() {
        let yaml = format!(
            "services:\n  \
               traefik:\n    \
                 image: traefik:v3.2\n    \
                 container_name: traefik\n    \
                 restart: unless-stopped\n    \
                 command:\n      \
                   - \"--providers.docker=true\"\n      \
                   - \"--providers.docker.exposedbydefault=false\"\n      \
                   - \"--providers.docker.network={PROXY_NETWORK}\"\n      \
                   - \"--entrypoints.web.address=:80\"\n      \
                   - \"--entrypoints.web.http.redirections.entrypoint.to=websecure\"\n      \
                   - \"--entrypoints.web.http.redirections.entrypoint.scheme=https\"\n      \
                   - \"--entrypoints.websecure.address=:443\"\n      \
                   - \"--certificatesresolvers.le.acme.email={acme_email}\"\n      \
                   - \"--certificatesresolvers.le.acme.storage=/acme.json\"\n      \
                   - \"--certificatesresolvers.le.acme.httpchallenge=true\"\n      \
                   - \"--certificatesresolvers.le.acme.httpchallenge.entrypoint=web\"\n      \
                   - \"--metrics.prometheus=true\"\n      \
                   - \"--metrics.prometheus.entrypoint=metrics\"\n      \
                   - \"--entrypoints.metrics.address=:8082\"\n    \
                 ports:\n      \
                   - \"80:80\"\n      \
                   - \"443:443\"\n      \
                   - \"127.0.0.1:8082:8082\"\n    \
                 volumes:\n      \
                   - /var/run/docker.sock:/var/run/docker.sock:ro\n      \
                   - {INFRA_DIR}/acme.json:/acme.json\n    \
                 networks:\n      \
                   - {PROXY_NETWORK}\n\n\
             networks:\n  \
               {PROXY_NETWORK}:\n    \
                 external: true\n"
        );
        fs::write(&compose_path, yaml)
            .map_err(|e| format!("Failed to write Traefik compose file: {e}"))?;
    }

    run_compose_with_timeout(&compose_path, &["up", "-d"], Duration::from_secs(120))?;
    Ok(())
}
