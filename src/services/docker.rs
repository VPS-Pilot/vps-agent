use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::fs_util::TempEnvFile;
use super::types::ServiceMeta;

const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

/// Isolated Docker config directory inside systemd's writable `PrivateTmp=true` namespace
/// so `docker login`/`pull`/`logout` never hit `/home/deploy/.docker/config.json` permission errors.
pub fn ensure_docker_config_dir() -> PathBuf {
    let dir = std::env::temp_dir().join("vps-agent-docker");
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn ensure_network(name: &str) -> Result<(), String> {
    if run_docker_with_timeout(&["network", "inspect", name], Duration::from_secs(15)).is_ok() {
        return Ok(());
    }
    run_docker_with_timeout(&["network", "create", name], Duration::from_secs(20))?;
    Ok(())
}

/// Inspects a running container's active `Config.Env` in RAM (used for Blue/Green env carryover).
pub fn inspect_container_env(name: &str) -> Result<Vec<String>, String> {
    let out = run_docker_with_timeout(
        &["inspect", "--format", "{{json .Config.Env}}", name],
        Duration::from_secs(15),
    )?;
    serde_json::from_str::<Vec<String>>(&out)
        .map_err(|e| format!("Failed to parse container env JSON: {e}"))
}

pub fn container_status(name: &str) -> String {
    match run_docker_with_timeout(
        &["inspect", "--format", "{{.State.Status}}", name],
        Duration::from_secs(10),
    ) {
        Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => "stopped".to_string(),
    }
}

pub fn run_managed_container(meta: &ServiceMeta, env_vars: &[String]) -> Result<(), String> {
    if meta.image.trim().is_empty() {
        return Err("Container image cannot be empty.".to_string());
    }
    ensure_network(&meta.network)?;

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
    if !meta.domain.trim().is_empty() {
        let router = format!("{}-{}", meta.project, meta.service);
        let labels = super::ingress::traefik_labels(&router, meta.domain.trim(), meta.container_port);
        args.extend(labels);
    }
    args.push(meta.image.clone());

    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    run_docker_with_timeout(&arg_refs, Duration::from_secs(180))?;

    if !meta.domain.trim().is_empty() {
        let _ = ensure_network(super::ingress::PROXY_NETWORK);
        let _ = run_docker_with_timeout(
            &["network", "connect", super::ingress::PROXY_NETWORK, &meta.container_name],
            Duration::from_secs(15),
        );
    }
    Ok(())
}

pub fn run_compose(compose_file: &Path, args: &[&str]) -> Result<String, String> {
    run_compose_with_timeout(compose_file, args, Duration::from_secs(60))
}

pub fn run_compose_with_timeout(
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

pub fn compose_status(compose_file: &Path) -> String {
    match run_compose(compose_file, &["ps", "--status", "running", "--quiet"]) {
        Ok(out) if !out.trim().is_empty() => "running".to_string(),
        Ok(_) => "stopped".to_string(),
        Err(_) => "unknown".to_string(),
    }
}

pub fn run_docker_with_timeout(args: &[&str], timeout: Duration) -> Result<String, String> {
    let docker_cfg = ensure_docker_config_dir();
    let child = Command::new("docker")
        .env("DOCKER_CONFIG", &docker_cfg)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to execute docker: {e}"))?;
    wait_child_capped(child, timeout)
}

pub fn run_docker_with_stdin(
    args: &[&str],
    stdin_data: &str,
    timeout: Duration,
) -> Result<String, String> {
    let docker_cfg = ensure_docker_config_dir();
    let mut child = Command::new("docker")
        .env("DOCKER_CONFIG", &docker_cfg)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to execute docker: {e}"))?;

    if let Some(mut sin) = child.stdin.take() {
        let _ = sin.write_all(stdin_data.as_bytes());
    }
    wait_child_capped(child, timeout)
}

fn drain_capped<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = (&mut reader).take(cap as u64).read_to_end(&mut buf);
    let _ = std::io::copy(&mut reader, &mut std::io::sink());
    buf
}

fn wait_child_capped(mut child: Child, timeout: Duration) -> Result<String, String> {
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
