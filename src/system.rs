use serde::Serialize;
use std::fs;
use std::process::Command;

#[derive(Debug, Clone, Serialize)]
pub struct SystemInfo {
    pub hostname: String,
    pub os_label: String,
    pub uptime_secs: u64,
    pub cpu_cores: f32,
    pub ram_total_mb: f32,
    pub ram_used_mb: f32,
    pub disk_total_gb: f32,
    pub disk_used_gb: f32,
}

pub fn collect_system_info() -> SystemInfo {
    let hostname = read_hostname();
    let os_label = read_os_label();
    let uptime_secs = read_uptime_secs();
    let cpu_cores = read_cpu_cores();
    let (ram_total_mb, ram_used_mb) = read_memory_mb();
    let (disk_total_gb, disk_used_gb) = read_disk_gb();

    SystemInfo {
        hostname,
        os_label,
        uptime_secs,
        cpu_cores,
        ram_total_mb,
        ram_used_mb,
        disk_total_gb,
        disk_used_gb,
    }
}

pub fn read_uptime_secs() -> u64 {
    fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .map(|v| v as u64)
        .unwrap_or(0)
}

fn read_hostname() -> String {
    if let Ok(h) = fs::read_to_string("/etc/hostname") {
        let trimmed = h.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    Command::new("hostname")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn read_os_label() -> String {
    if let Ok(content) = fs::read_to_string("/etc/os-release") {
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("PRETTY_NAME=") {
                return rest.trim_matches('"').to_string();
            }
        }
    }
    std::env::consts::OS.to_string()
}

fn read_cpu_cores() -> f32 {
    if let Ok(content) = fs::read_to_string("/proc/cpuinfo") {
        let count = content
            .lines()
            .filter(|l| l.starts_with("processor"))
            .count();
        if count > 0 {
            return count as f32;
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get() as f32)
        .unwrap_or(1.0)
}

fn read_memory_mb() -> (f32, f32) {
    let Ok(content) = fs::read_to_string("/proc/meminfo") else {
        return (0.0, 0.0);
    };
    let mut total_kb: f32 = 0.0;
    let mut avail_kb: f32 = 0.0;
    for line in content.lines() {
        if let Some(val) = parse_kb_line(line, "MemTotal:") {
            total_kb = val;
        } else if let Some(val) = parse_kb_line(line, "MemAvailable:") {
            avail_kb = val;
        }
    }
    let used_kb = (total_kb - avail_kb).max(0.0);
    (total_kb / 1024.0, used_kb / 1024.0)
}

fn parse_kb_line(line: &str, prefix: &str) -> Option<f32> {
    line.strip_prefix(prefix)?
        .split_whitespace()
        .next()?
        .parse::<f32>()
        .ok()
}

fn read_disk_gb() -> (f32, f32) {
    // `df -Pk /` prints 1024-byte blocks in a POSIX-standard single line
    let Ok(output) = Command::new("df").args(["-Pk", "/"]).output() else {
        return (0.0, 0.0);
    };
    if !output.status.success() {
        return (0.0, 0.0);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let Some(line) = text.lines().nth(1) else {
        return (0.0, 0.0);
    };
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() < 3 {
        return (0.0, 0.0);
    }
    let total_kb = cols[1].parse::<f32>().unwrap_or(0.0);
    let used_kb = cols[2].parse::<f32>().unwrap_or(0.0);
    (total_kb / (1024.0 * 1024.0), used_kb / (1024.0 * 1024.0))
}
