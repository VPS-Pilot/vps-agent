use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::docker::run_docker_with_timeout;

const MAX_RING_SAMPLES: usize = 120;

#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatSample {
    pub ts: u64,
    pub cpu_cores: f32,
    pub ram_used_mb: f32,
    pub rx_kbps: f32,
    pub tx_kbps: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatsResponse {
    pub running: bool,
    pub container_id: String,
    pub disk_used_gb: f32,
    pub current: Option<ServiceStatSample>,
    pub history: Vec<ServiceStatSample>,
}

struct CachedContainer {
    container_name: String,
    container_id: String,
    pid: u64,
    last_cpu_usec: u64,
    last_rx_bytes: u64,
    last_tx_bytes: u64,
    last_ts_ms: u64,
    history: VecDeque<ServiceStatSample>,
}

fn cache() -> &'static Mutex<HashMap<String, CachedContainer>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedContainer>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Inspects container ID and PID once (cached until container stops or changes).
fn inspect_id_and_pid(container_name: &str) -> Option<(String, u64)> {
    let out = run_docker_with_timeout(
        &["inspect", "--format", "{{.Id}} {{.State.Pid}}", container_name],
        Duration::from_secs(5),
    )
    .ok()?;
    let mut parts = out.trim().split_whitespace();
    let id = parts.next()?.trim().to_string();
    let pid = parts.next()?.trim().parse::<u64>().ok()?;
    if id.is_empty() || pid == 0 {
        return None;
    }
    Some((id, pid))
}

/// Reads Linux cgroup v2 `memory.current` (falls back to cgroup v1 path if needed).
fn read_memory_mb(container_id: &str) -> f32 {
    let v2 = format!("/sys/fs/cgroup/system.slice/docker-{container_id}.scope/memory.current");
    let v2_alt = format!("/sys/fs/cgroup/docker/{container_id}/memory.current");
    let v1 = format!("/sys/fs/cgroup/memory/docker/{container_id}/memory.usage_in_bytes");
    for path in [v2, v2_alt, v1] {
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(bytes) = raw.trim().parse::<f64>() {
                return (bytes / (1024.0 * 1024.0)) as f32;
            }
        }
    }
    0.0
}

/// Reads Linux cgroup v2 `cpu.stat` `usage_usec` (microseconds).
fn read_cpu_usec(container_id: &str) -> Option<u64> {
    let v2 = format!("/sys/fs/cgroup/system.slice/docker-{container_id}.scope/cpu.stat");
    let v2_alt = format!("/sys/fs/cgroup/docker/{container_id}/cpu.stat");
    for path in [v2, v2_alt] {
        if let Ok(raw) = fs::read_to_string(&path) {
            for line in raw.lines() {
                if let Some(rest) = line.strip_prefix("usage_usec ") {
                    if let Ok(v) = rest.trim().parse::<u64>() {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

/// Reads `/proc/<pid>/net/dev` summing all non-loopback interfaces.
fn read_net_bytes(pid: u64) -> Option<(u64, u64)> {
    let raw = fs::read_to_string(format!("/proc/{pid}/net/dev")).ok()?;
    let mut rx_total: u64 = 0;
    let mut tx_total: u64 = 0;
    for line in raw.lines().skip(2) {
        let Some((iface, stats)) = line.split_once(':') else {
            continue;
        };
        if iface.trim() == "lo" {
            continue;
        }
        let cols: Vec<&str> = stats.split_whitespace().collect();
        if cols.len() >= 9 {
            rx_total = rx_total.saturating_add(cols[0].parse::<u64>().unwrap_or(0));
            tx_total = tx_total.saturating_add(cols[8].parse::<u64>().unwrap_or(0));
        }
    }
    Some((rx_total, tx_total))
}

/// Lightweight per-service live metrics using cgroup v2 + `/proc/<pid>/net/dev`.
/// Spawns zero subprocesses on steady polls.
pub fn read_service_stats(key: &str, container_name: &str, disk_used_gb: f32) -> ServiceStatsResponse {
    let ts_ms = now_ms();
    let ts_sec = ts_ms / 1000;

    let mut map = match cache().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };

    // Refresh cached (id, pid) only if missing, renamed, or /proc/<pid> disappeared.
    let needs_refresh = match map.get(key) {
        None => true,
        Some(c) => {
            c.container_name != container_name
                || !std::path::Path::new(&format!("/proc/{}", c.pid)).exists()
        }
    };

    if needs_refresh {
        let Some((id, pid)) = inspect_id_and_pid(container_name) else {
            let history = map
                .get(key)
                .map(|c| c.history.iter().cloned().collect())
                .unwrap_or_default();
            return ServiceStatsResponse {
                running: false,
                container_id: String::new(),
                disk_used_gb,
                current: None,
                history,
            };
        };
        let cpu_usec = read_cpu_usec(&id).unwrap_or(0);
        let (rx, tx) = read_net_bytes(pid).unwrap_or((0, 0));
        let history = map
            .remove(key)
            .map(|c| c.history)
            .unwrap_or_else(|| VecDeque::with_capacity(MAX_RING_SAMPLES));
        map.insert(
            key.to_string(),
            CachedContainer {
                container_name: container_name.to_string(),
                container_id: id,
                pid,
                last_cpu_usec: cpu_usec,
                last_rx_bytes: rx,
                last_tx_bytes: tx,
                last_ts_ms: ts_ms,
                history,
            },
        );
    }

    let entry = map.get_mut(key).unwrap();
    let ram_used_mb = read_memory_mb(&entry.container_id);
    let cpu_usec = read_cpu_usec(&entry.container_id).unwrap_or(entry.last_cpu_usec);
    let (rx, tx) = read_net_bytes(entry.pid).unwrap_or((entry.last_rx_bytes, entry.last_tx_bytes));

    let dt_ms = ts_ms.saturating_sub(entry.last_ts_ms);
    let (cpu_cores, rx_kbps, tx_kbps) = if dt_ms >= 200 {
        let dt_secs = (dt_ms as f64) / 1000.0;
        let d_cpu_usec = cpu_usec.saturating_sub(entry.last_cpu_usec) as f64;
        let cpu = (d_cpu_usec / (dt_secs * 1_000_000.0)) as f32;
        let rx_k = ((rx.saturating_sub(entry.last_rx_bytes) as f64) / 1024.0 / dt_secs) as f32;
        let tx_k = ((tx.saturating_sub(entry.last_tx_bytes) as f64) / 1024.0 / dt_secs) as f32;
        entry.last_cpu_usec = cpu_usec;
        entry.last_rx_bytes = rx;
        entry.last_tx_bytes = tx;
        entry.last_ts_ms = ts_ms;
        (cpu, rx_k, tx_k)
    } else {
        let prev = entry.history.back();
        (
            prev.map(|p| p.cpu_cores).unwrap_or(0.0),
            prev.map(|p| p.rx_kbps).unwrap_or(0.0),
            prev.map(|p| p.tx_kbps).unwrap_or(0.0),
        )
    };

    let sample = ServiceStatSample {
        ts: ts_sec,
        cpu_cores,
        ram_used_mb,
        rx_kbps,
        tx_kbps,
    };

    // Append at most once every 2 seconds to keep the ring buffer clean.
    let should_push = entry
        .history
        .back()
        .map(|b| ts_sec.saturating_sub(b.ts) >= 2)
        .unwrap_or(true);
    if should_push {
        entry.history.push_back(sample.clone());
        while entry.history.len() > MAX_RING_SAMPLES {
            entry.history.pop_front();
        }
        crate::db::record_metric_10s(
            key,
            ts_sec as i64,
            sample.cpu_cores,
            sample.ram_used_mb,
            sample.rx_kbps,
            sample.tx_kbps,
        );
    }

    ServiceStatsResponse {
        running: true,
        container_id: entry.container_id.clone(),
        disk_used_gb,
        current: Some(sample),
        history: entry.history.iter().cloned().collect(),
    }
}
