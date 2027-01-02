use std::fs;
use std::net::{Ipv4Addr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::docker::{container_status, ensure_network, run_compose_with_timeout};

pub const PROXY_NETWORK: &str = "proxy";
const INFRA_DIR: &str = "/opt/infra";
const DYNAMIC_DIR: &str = "/opt/infra/dynamic";

fn sanitize_label(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

pub fn router_name(project: &str, service: &str) -> String {
    format!("dp-{}-{}", sanitize_label(project), sanitize_label(service))
}

pub fn dynamic_route_path(project: &str, service: &str) -> PathBuf {
    Path::new(DYNAMIC_DIR).join(format!(
        "{}-{}.yml",
        sanitize_label(project),
        sanitize_label(service)
    ))
}

pub fn normalize_domain(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_lowercase()
}

pub fn validate_domain(domain: &str) -> Result<(), String> {
    if domain.is_empty()
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains(' ')
        || domain.contains('/')
        || domain.contains(':')
    {
        return Err(format!("Invalid domain '{domain}'"));
    }
    Ok(())
}

/// Builds a zero-DNS auto domain (`<service>-<project>.<dashed-ip>.sslip.io` or `.nip.io`).
pub fn build_auto_domain(
    project: &str,
    service: &str,
    public_ip: &str,
    suffix: &str,
) -> Result<String, String> {
    let ip: Ipv4Addr = public_ip
        .trim()
        .parse()
        .map_err(|_| format!("Invalid VPS public IPv4 '{public_ip}'"))?;
    let dashed = ip.to_string().replace('.', "-");
    let chosen_suffix = match suffix.trim().trim_start_matches('.').to_lowercase().as_str() {
        "nip.io" => "nip.io",
        _ => "sslip.io",
    };
    let svc = sanitize_label(service);
    let proj = sanitize_label(project);
    let sub = if !proj.is_empty() {
        format!("{svc}-{proj}")
    } else {
        svc
    };
    Ok(format!("{sub}.{dashed}.{chosen_suffix}"))
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    if a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168) {
        return false;
    }
    // Tailscale / CGNAT range 100.64.0.0/10
    if a == 100 && (64..=127).contains(&b) {
        return false;
    }
    true
}

/// Detects the VPS's public IPv4 address via `ip -4 -o addr show scope global`.
pub fn detect_public_ipv4() -> Option<String> {
    let output = Command::new("ip")
        .args(["-4", "-o", "addr", "show", "scope", "global"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let _idx = parts.next();
        let iface = parts.next().unwrap_or("");
        if iface == "lo"
            || iface.starts_with("tailscale")
            || iface.starts_with("docker")
            || iface.starts_with("br-")
            || iface.starts_with("veth")
        {
            continue;
        }
        let mut prev = "";
        for tok in parts {
            if prev == "inet" {
                let ip_str = tok.split('/').next().unwrap_or("");
                if let Ok(ip) = ip_str.parse::<Ipv4Addr>() {
                    if is_public_ipv4(ip) {
                        return Some(ip.to_string());
                    }
                }
                break;
            }
            prev = tok;
        }
    }
    None
}

/// Pre-flight DNS check before issuing a Let's Encrypt cert for a custom domain.
/// Prevents burning ACME rate limits when the A record is missing or proxied.
pub fn verify_domain_dns(domain: &str, expected_ip: &str) -> Result<(), String> {
    let expected: Ipv4Addr = expected_ip
        .trim()
        .parse()
        .map_err(|_| format!("Invalid expected VPS IPv4 '{expected_ip}'"))?;

    let addrs = (domain, 443)
        .to_socket_addrs()
        .map_err(|_| {
            format!(
                "Point DNS A record for {domain} → {expected} (Cloudflare Proxy OFF / DNS-only), then click Retry."
            )
        })?;

    let mut found: Vec<String> = Vec::new();
    for addr in addrs {
        if let std::net::SocketAddr::V4(v4) = addr {
            let ip = *v4.ip();
            if ip == expected {
                return Ok(());
            }
            let s = ip.to_string();
            if !found.contains(&s) {
                found.push(s);
            }
        }
    }

    if found.is_empty() {
        Err(format!(
            "Point DNS A record for {domain} → {expected} (Cloudflare Proxy OFF / DNS-only), then click Retry."
        ))
    } else {
        Err(format!(
            "Point DNS A record for {domain} → {expected} (Cloudflare Proxy OFF / DNS-only), then click Retry. (Currently resolves to: {})",
            found.join(", ")
        ))
    }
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

fn ensure_infra_dirs() -> Result<(), String> {
    fs::create_dir_all(DYNAMIC_DIR).map_err(|e| {
        format!(
            "Failed to create '{DYNAMIC_DIR}': {e}. Ensure '{INFRA_DIR}' exists, is owned by the agent user, and is listed in ReadWritePaths in vps-agent.service."
        )
    })
}

/// Lazily bootstraps Traefik (dynamic file provider) + `proxy` network + `ufw 80/443`.
/// Subsequent calls return immediately in <1ms once Traefik is running with the file provider.
pub fn ensure_traefik(email: &str, domain: &str) -> Result<(), String> {
    ensure_network(PROXY_NETWORK)?;
    ensure_infra_dirs()?;

    let compose_path = Path::new(INFRA_DIR).join("docker-compose.yml");
    let has_file_provider = fs::read_to_string(&compose_path)
        .map(|s| s.contains("--providers.file.directory=/dynamic") && !s.contains("--providers.docker=true"))
        .unwrap_or(false);

    if container_status("traefik") == "running" && has_file_provider {
        return Ok(());
    }

    run_ufw_allow("80");
    run_ufw_allow("443");

    let acme_path = Path::new(INFRA_DIR).join("acme.json");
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

    let mut rewrote_compose = false;
    if !has_file_provider {
        let yaml = format!(
            "services:\n  \
               traefik:\n    \
                 image: traefik:v3.2\n    \
                 container_name: traefik\n    \
                 restart: unless-stopped\n    \
                 command:\n      \
                   - \"--providers.file.directory=/dynamic\"\n      \
                   - \"--providers.file.watch=true\"\n      \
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
                   - {INFRA_DIR}/acme.json:/acme.json\n      \
                   - {DYNAMIC_DIR}:/dynamic:ro\n    \
                 networks:\n      \
                   - {PROXY_NETWORK}\n\n\
             networks:\n  \
               {PROXY_NETWORK}:\n    \
                 external: true\n"
        );
        fs::write(&compose_path, yaml)
            .map_err(|e| format!("Failed to write Traefik compose file: {e}"))?;
        rewrote_compose = true;
    }

    let args: &[&str] = if rewrote_compose {
        &["up", "-d", "--force-recreate"]
    } else {
        &["up", "-d"]
    };
    run_compose_with_timeout(&compose_path, args, Duration::from_secs(120))?;
    Ok(())
}

/// Atomically writes `/opt/infra/dynamic/<project>-<service>.yml` with one router per domain
/// (all sharing the same upstream service) so Traefik issues independent Let's Encrypt certs
/// per domain and hot-reloads in <10ms with zero container restarts.
pub fn write_dynamic_route(
    project: &str,
    service: &str,
    domains: &[String],
    upstream_container: &str,
    port: u16,
) -> Result<PathBuf, String> {
    if domains.is_empty() {
        remove_dynamic_route(project, service)?;
        return Ok(dynamic_route_path(project, service));
    }
    ensure_infra_dirs()?;
    let svc_name = router_name(project, service);
    let target_port = if port > 0 { port } else { 8080 };
    let target_path = dynamic_route_path(project, service);
    let tmp_path = target_path.with_extension("yml.tmp");

    let mut routers_yaml = String::new();
    for (idx, domain) in domains.iter().enumerate() {
        let rname = if idx == 0 {
            svc_name.clone()
        } else {
            format!("{svc_name}-{idx}")
        };
        routers_yaml.push_str(&format!(
            "    {rname}:\n      \
               rule: \"Host(`{domain}`)\"\n      \
               entryPoints: [\"websecure\"]\n      \
               service: {svc_name}\n      \
               tls:\n        \
                 certResolver: le\n"
        ));
    }

    let yaml = format!(
        "http:\n  \
           routers:\n{routers_yaml}  \
           services:\n    \
             {svc_name}:\n      \
               loadBalancer:\n        \
                 servers:\n          \
                   - url: \"http://{upstream_container}:{target_port}\"\n"
    );

    fs::write(&tmp_path, yaml)
        .map_err(|e| format!("Failed to write dynamic route temp file: {e}"))?;
    fs::rename(&tmp_path, &target_path)
        .map_err(|e| format!("Failed to activate dynamic route '{}': {e}", target_path.display()))?;
    Ok(target_path)
}

/// Deletes `/opt/infra/dynamic/<project>-<service>.yml`, instantly returning the service
/// to internal-only without restarting its container.
pub fn remove_dynamic_route(project: &str, service: &str) -> Result<(), String> {
    let target_path = dynamic_route_path(project, service);
    match fs::remove_file(&target_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Failed to remove dynamic route '{}': {e}", target_path.display())),
    }
}
