mod auth;
mod config;
mod db;
mod services;
mod system;

use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use serde::Serialize;
use serde_json::json;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::auth::is_authorized;
use crate::config::{default_config_path, load_config};
use crate::services::{
    clear_service_domain, create_postgres_database, create_service, create_valkey_database,
    delete_service, deploy_service, list_deployments, list_service_env_keys, list_services,
    rollback_service, service_logs, service_stats, set_service_domain, start_service, stop_service,
    sync_service_env, update_service_settings, CreatePostgresRequest, CreateServiceRequest,
    CreateValkeyRequest, DeployRequest, SetDomainRequest, SyncEnvRequest, UpdateSettingsRequest,
};
use crate::system::{collect_system_info, read_uptime_secs};

const AGENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_CONCURRENT_REQUESTS: usize = 16;

fn main() {
    let cfg_path = default_config_path();
    let cfg = match load_config(&cfg_path) {
        Ok(c) => Arc::new(c),
        Err(err) => {
            eprintln!("[vps-agent] {err}");
            std::process::exit(1);
        }
    };

    let db_path = db::default_db_path();
    if let Err(err) = db::init_db(&db_path) {
        eprintln!("[vps-agent] SQLite disabled: {err}");
    } else {
        println!("[vps-agent] SQLite ready at {}", db_path.display());
        let apps_dir = cfg.apps_dir.clone();
        thread::spawn(move || {
            let mut tick: u64 = 0;
            loop {
                thread::sleep(std::time::Duration::from_secs(10));
                tick = tick.wrapping_add(1);
                if let Ok(list) = list_services(&apps_dir) {
                    for s in list {
                        if s.status == "running" {
                            let _ = service_stats(&apps_dir, &s.project, &s.service);
                        }
                    }
                }
                // Roll up + prune every 5 minutes (30 * 10s), incremental_vacuum every hour (360 * 10s).
                if tick % 30 == 0 {
                    db::rollup_and_prune(tick % 360 == 0);
                }
            }
        });
    }

    let server = match Server::http(&cfg.bind_addr) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("[vps-agent] Failed to bind {}: {err}", cfg.bind_addr);
            std::process::exit(1);
        }
    };

    println!(
        "[vps-agent v{AGENT_VERSION}] listening on http://{} (apps_dir: {})",
        cfg.bind_addr, cfg.apps_dir
    );

    let in_flight = Arc::new(AtomicUsize::new(0));

    for request in server.incoming_requests() {
        let prev = in_flight.fetch_add(1, Ordering::AcqRel);
        if prev >= MAX_CONCURRENT_REQUESTS {
            in_flight.fetch_sub(1, Ordering::AcqRel);
            respond_json(
                request,
                503,
                &json!({ "error": "Server busy — try again shortly" }),
            );
            continue;
        }

        let cfg = Arc::clone(&cfg);
        let in_flight_done = Arc::clone(&in_flight);
        thread::spawn(move || {
            handle_request(request, &cfg);
            in_flight_done.fetch_sub(1, Ordering::AcqRel);
        });
    }
}

fn handle_request(mut request: Request, cfg: &crate::config::AgentConfig) {
    let auth_header = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
        .map(|h| h.value.as_str().to_string());

    if !is_authorized(auth_header.as_deref(), &cfg.token) {
        respond_json(request, 401, &json!({ "error": "Unauthorized" }));
        return;
    }

    let method = request.method().clone();
    let raw_url = request.url().to_string();
    let (path, query) = match raw_url.split_once('?') {
        Some((p, q)) => (p, q),
        None => (raw_url.as_str(), ""),
    };
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    match (method, segments.as_slice()) {
        (Method::Get, ["health"]) => {
            respond_json(
                request,
                200,
                &json!({
                    "ok": true,
                    "agent_version": AGENT_VERSION,
                    "uptime_secs": read_uptime_secs(),
                }),
            );
        }
        (Method::Get, ["system", "info"]) => {
            let info = collect_system_info();
            respond_json(request, 200, &info);
        }
        (Method::Get, ["services"]) => match list_services(&cfg.apps_dir) {
            Ok(list) => respond_json(request, 200, &json!({ "services": list })),
            Err(err) => respond_json(request, 500, &json!({ "error": err })),
        },
        (Method::Post, ["databases", "postgres"]) => {
            const MAX_BODY_BYTES: usize = 64 * 1024;
            let mut buf = Vec::new();
            if let Err(err) = request
                .as_reader()
                .take((MAX_BODY_BYTES + 1) as u64)
                .read_to_end(&mut buf)
            {
                respond_json(request, 400, &json!({ "error": format!("Bad body: {err}") }));
                return;
            }
            if buf.len() > MAX_BODY_BYTES {
                respond_json(
                    request,
                    413,
                    &json!({ "error": "Payload too large (max 64 KB)" }),
                );
                return;
            }
            let body = match String::from_utf8(buf) {
                Ok(s) => s,
                Err(err) => {
                    respond_json(
                        request,
                        400,
                        &json!({ "error": format!("Invalid UTF-8 body: {err}") }),
                    );
                    return;
                }
            };
            let payload: CreatePostgresRequest = match serde_json::from_str(&body) {
                Ok(p) => p,
                Err(err) => {
                    respond_json(
                        request,
                        400,
                        &json!({ "error": format!("Invalid JSON: {err}") }),
                    );
                    return;
                }
            };
            match create_postgres_database(&cfg.apps_dir, &cfg.bind_addr, &payload) {
                Ok(summary) => respond_json(request, 201, &summary),
                Err(err) => respond_json(request, 400, &json!({ "error": err })),
            }
        }
        (Method::Post, ["databases", "valkey"]) => {
            const MAX_BODY_BYTES: usize = 64 * 1024;
            let mut buf = Vec::new();
            if let Err(err) = request
                .as_reader()
                .take((MAX_BODY_BYTES + 1) as u64)
                .read_to_end(&mut buf)
            {
                respond_json(request, 400, &json!({ "error": format!("Bad body: {err}") }));
                return;
            }
            if buf.len() > MAX_BODY_BYTES {
                respond_json(
                    request,
                    413,
                    &json!({ "error": "Payload too large (max 64 KB)" }),
                );
                return;
            }
            let body = match String::from_utf8(buf) {
                Ok(s) => s,
                Err(err) => {
                    respond_json(
                        request,
                        400,
                        &json!({ "error": format!("Invalid UTF-8 body: {err}") }),
                    );
                    return;
                }
            };
            let payload: CreateValkeyRequest = match serde_json::from_str(&body) {
                Ok(p) => p,
                Err(err) => {
                    respond_json(
                        request,
                        400,
                        &json!({ "error": format!("Invalid JSON: {err}") }),
                    );
                    return;
                }
            };
            match create_valkey_database(&cfg.apps_dir, &cfg.bind_addr, &payload) {
                Ok(summary) => respond_json(request, 201, &summary),
                Err(err) => respond_json(request, 400, &json!({ "error": err })),
            }
        }
        (Method::Post, ["services"]) => {
            const MAX_BODY_BYTES: usize = 256 * 1024;
            let mut buf = Vec::new();
            if let Err(err) = request
                .as_reader()
                .take((MAX_BODY_BYTES + 1) as u64)
                .read_to_end(&mut buf)
            {
                respond_json(request, 400, &json!({ "error": format!("Bad body: {err}") }));
                return;
            }
            if buf.len() > MAX_BODY_BYTES {
                respond_json(
                    request,
                    413,
                    &json!({ "error": "Payload too large (max 256 KB)" }),
                );
                return;
            }
            let body = match String::from_utf8(buf) {
                Ok(s) => s,
                Err(err) => {
                    respond_json(
                        request,
                        400,
                        &json!({ "error": format!("Invalid UTF-8 body: {err}") }),
                    );
                    return;
                }
            };
            let payload: CreateServiceRequest = match serde_json::from_str(&body) {
                Ok(p) => p,
                Err(err) => {
                    respond_json(
                        request,
                        400,
                        &json!({ "error": format!("Invalid JSON: {err}") }),
                    );
                    return;
                }
            };
            match create_service(&cfg.apps_dir, &payload) {
                Ok(summary) => respond_json(request, 201, &summary),
                Err(err) => respond_json(request, 400, &json!({ "error": err })),
            }
        }
        (Method::Post, ["services", project, service, "env"]) => {
            const MAX_BODY_BYTES: usize = 256 * 1024;
            let mut buf = Vec::new();
            if let Err(err) = request
                .as_reader()
                .take((MAX_BODY_BYTES + 1) as u64)
                .read_to_end(&mut buf)
            {
                respond_json(request, 400, &json!({ "error": format!("Bad body: {err}") }));
                return;
            }
            if buf.len() > MAX_BODY_BYTES {
                respond_json(
                    request,
                    413,
                    &json!({ "error": "Payload too large (max 256 KB)" }),
                );
                return;
            }
            let body = match String::from_utf8(buf) {
                Ok(s) => s,
                Err(err) => {
                    respond_json(
                        request,
                        400,
                        &json!({ "error": format!("Invalid UTF-8 body: {err}") }),
                    );
                    return;
                }
            };
            let payload: SyncEnvRequest = match serde_json::from_str(&body) {
                Ok(p) => p,
                Err(err) => {
                    respond_json(
                        request,
                        400,
                        &json!({ "error": format!("Invalid JSON: {err}") }),
                    );
                    return;
                }
            };
            match sync_service_env(&cfg.apps_dir, project, service, &payload) {
                Ok(out) => respond_json(request, 200, &json!({ "ok": true, "output": out })),
                Err(err) => respond_json(request, 400, &json!({ "error": err })),
            }
        }
        (Method::Post, ["services", project, service, "deploy"]) => {
            const MAX_BODY_BYTES: usize = 256 * 1024;
            let mut buf = Vec::new();
            if let Err(err) = request
                .as_reader()
                .take((MAX_BODY_BYTES + 1) as u64)
                .read_to_end(&mut buf)
            {
                respond_json(request, 400, &json!({ "error": format!("Bad body: {err}") }));
                return;
            }
            if buf.len() > MAX_BODY_BYTES {
                respond_json(
                    request,
                    413,
                    &json!({ "error": "Payload too large (max 256 KB)" }),
                );
                return;
            }
            let body = match String::from_utf8(buf) {
                Ok(s) => s,
                Err(err) => {
                    respond_json(
                        request,
                        400,
                        &json!({ "error": format!("Invalid UTF-8 body: {err}") }),
                    );
                    return;
                }
            };
            let payload: DeployRequest = match serde_json::from_str(&body) {
                Ok(p) => p,
                Err(err) => {
                    respond_json(
                        request,
                        400,
                        &json!({ "error": format!("Invalid JSON: {err}") }),
                    );
                    return;
                }
            };
            match deploy_service(&cfg.apps_dir, project, service, &payload) {
                Ok(res) => respond_json(request, 200, &res),
                Err(err) => respond_json(request, 500, &json!({ "error": err })),
            }
        }
        (Method::Post, ["services", project, service, "rollback"]) => {
            match rollback_service(&cfg.apps_dir, project, service) {
                Ok(res) => respond_json(request, 200, &res),
                Err(err) => respond_json(request, 500, &json!({ "error": err })),
            }
        }
        (Method::Post, ["services", project, service, "start"]) => {
            match start_service(&cfg.apps_dir, project, service) {
                Ok(out) => respond_json(request, 200, &json!({ "ok": true, "output": out })),
                Err(err) => respond_json(request, 400, &json!({ "error": err })),
            }
        }
        (Method::Post, ["services", project, service, "stop"]) => {
            match stop_service(&cfg.apps_dir, project, service) {
                Ok(out) => respond_json(request, 200, &json!({ "ok": true, "output": out })),
                Err(err) => respond_json(request, 400, &json!({ "error": err })),
            }
        }
        (Method::Delete, ["services", project, service]) => {
            match delete_service(&cfg.apps_dir, project, service) {
                Ok(out) => respond_json(request, 200, &json!({ "ok": true, "output": out })),
                Err(err) => respond_json(request, 400, &json!({ "error": err })),
            }
        }
        (Method::Get, ["services", project, service, "logs"]) => {
            let tail = parse_query_usize(query, "tail").unwrap_or(100);
            let since = parse_query_u64(query, "since");
            let until = parse_query_u64(query, "until");
            match service_logs(&cfg.apps_dir, project, service, tail, since, until) {
                Ok(logs) => respond_json(request, 200, &json!({ "logs": logs })),
                Err(err) => respond_json(request, 400, &json!({ "error": err })),
            }
        }
        (Method::Get, ["services", project, service, "deployments"]) => {
            match list_deployments(&cfg.apps_dir, project, service) {
                Ok(deployments) => respond_json(request, 200, &json!({ "deployments": deployments })),
                Err(err) => respond_json(request, 404, &json!({ "error": err })),
            }
        }
        (Method::Get, ["services", project, service, "env"]) => {
            match list_service_env_keys(&cfg.apps_dir, project, service) {
                Ok((keys, source)) => respond_json(request, 200, &json!({ "keys": keys, "source": source })),
                Err(err) => respond_json(request, 404, &json!({ "error": err })),
            }
        }
        (Method::Get, ["services", project, service, "stats"]) => {
            match service_stats(&cfg.apps_dir, project, service) {
                Ok(stats) => respond_json(request, 200, &stats),
                Err(err) => respond_json(request, 404, &json!({ "error": err })),
            }
        }
        (Method::Post, ["services", project, service, "domain"]) => {
            const MAX_BODY_BYTES: usize = 16 * 1024;
            let mut buf = Vec::new();
            if let Err(err) = request
                .as_reader()
                .take((MAX_BODY_BYTES + 1) as u64)
                .read_to_end(&mut buf)
            {
                respond_json(request, 400, &json!({ "error": format!("Bad body: {err}") }));
                return;
            }
            let body = match String::from_utf8(buf) {
                Ok(s) => s,
                Err(err) => {
                    respond_json(request, 400, &json!({ "error": format!("Invalid UTF-8: {err}") }));
                    return;
                }
            };
            let payload: SetDomainRequest = match serde_json::from_str(&body) {
                Ok(p) => p,
                Err(err) => {
                    respond_json(request, 400, &json!({ "error": format!("Invalid JSON: {err}") }));
                    return;
                }
            };
            match set_service_domain(&cfg.apps_dir, project, service, &payload) {
                Ok(summary) => respond_json(request, 200, &summary),
                Err(err) => respond_json(request, 400, &json!({ "error": err })),
            }
        }
        (Method::Delete, ["services", project, service, "domain"]) => {
            let domain = parse_query_str(query, "domain");
            match clear_service_domain(&cfg.apps_dir, project, service, domain.as_deref()) {
                Ok(summary) => respond_json(request, 200, &summary),
                Err(err) => respond_json(request, 400, &json!({ "error": err })),
            }
        }
        (Method::Patch, ["services", project, service, "settings"]) => {
            const MAX_BODY_BYTES: usize = 64 * 1024;
            let mut buf = Vec::new();
            if let Err(err) = request
                .as_reader()
                .take((MAX_BODY_BYTES + 1) as u64)
                .read_to_end(&mut buf)
            {
                respond_json(request, 400, &json!({ "error": format!("Bad body: {err}") }));
                return;
            }
            if buf.len() > MAX_BODY_BYTES {
                respond_json(
                    request,
                    413,
                    &json!({ "error": "Payload too large (max 64 KB)" }),
                );
                return;
            }
            let body = match String::from_utf8(buf) {
                Ok(s) => s,
                Err(err) => {
                    respond_json(
                        request,
                        400,
                        &json!({ "error": format!("Invalid UTF-8 body: {err}") }),
                    );
                    return;
                }
            };
            let payload: UpdateSettingsRequest = match serde_json::from_str(&body) {
                Ok(p) => p,
                Err(err) => {
                    respond_json(
                        request,
                        400,
                        &json!({ "error": format!("Invalid JSON: {err}") }),
                    );
                    return;
                }
            };
            match update_service_settings(&cfg.apps_dir, project, service, &payload) {
                Ok(summary) => respond_json(request, 200, &summary),
                Err(err) => respond_json(request, 400, &json!({ "error": err })),
            }
        }
        _ => {
            respond_json(request, 404, &json!({ "error": "Not found" }));
        }
    }
}

fn parse_query_usize(query: &str, key: &str) -> Option<usize> {
    parse_query_u64(query, key).map(|v| v as usize)
}

fn parse_query_str(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key && !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn parse_query_u64(query: &str, key: &str) -> Option<u64> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return v.parse::<u64>().ok();
            }
        }
    }
    None
}

fn respond_json<T: Serialize>(request: Request, status: u16, payload: &T) {
    let body = serde_json::to_string(payload).unwrap_or_else(|_| "{\"error\":\"serialize\"}".to_string());
    let header = Header::from_bytes("Content-Type", "application/json").unwrap();
    let response = Response::from_string(body)
        .with_status_code(StatusCode(status))
        .with_header(header);
    let _ = request.respond(response);
}
