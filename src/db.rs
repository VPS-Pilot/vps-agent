use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};

use crate::services::DeploymentRecord;

static DB: OnceLock<Mutex<Connection>> = OnceLock::new();

pub fn default_db_path() -> PathBuf {
    if let Ok(p) = std::env::var("VPS_AGENT_DB") {
        let t = p.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    PathBuf::from("/opt/vps-agent/agent.db")
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Opens `/opt/vps-agent/agent.db` (or fallback path) with WAL mode, incremental vacuum,
/// and a 1 MB page cache cap, then initializes the lightweight schema.
pub fn init_db(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let conn = Connection::open(path)
        .map_err(|e| format!("Failed to open SQLite DB '{}': {e}", path.display()))?;

    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA auto_vacuum = INCREMENTAL;
        PRAGMA cache_size = -1024;

        CREATE TABLE IF NOT EXISTS services (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            key        TEXT NOT NULL UNIQUE
        );

        -- Raw 10s samples (auto-pruned after 24h)
        CREATE TABLE IF NOT EXISTS metrics_10s (
            service_id INTEGER NOT NULL,
            ts         INTEGER NOT NULL,
            cpu_bps    INTEGER NOT NULL,
            mem_kb     INTEGER NOT NULL,
            net_rx_kb  INTEGER NOT NULL,
            net_tx_kb  INTEGER NOT NULL,
            PRIMARY KEY (service_id, ts)
        ) WITHOUT ROWID;

        -- 5m rollups (auto-pruned after 60d)
        CREATE TABLE IF NOT EXISTS metrics_5m (
            service_id INTEGER NOT NULL,
            ts         INTEGER NOT NULL,
            cpu_avg    INTEGER NOT NULL,
            cpu_max    INTEGER NOT NULL,
            mem_kb     INTEGER NOT NULL,
            net_rx_kb  INTEGER NOT NULL,
            net_tx_kb  INTEGER NOT NULL,
            disk_mb    INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (service_id, ts)
        ) WITHOUT ROWID;

        -- Capped deploy history (last 15 per service)
        CREATE TABLE IF NOT EXISTS deployments (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            service_id  INTEGER NOT NULL,
            ts          INTEGER NOT NULL,
            commit_sha  TEXT NOT NULL,
            image       TEXT NOT NULL,
            status      TEXT NOT NULL,
            duration_ms INTEGER NOT NULL,
            error       TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS idx_deploys_svc_ts ON deployments(service_id, ts DESC);
        ",
    )
    .map_err(|e| format!("Failed to initialize SQLite schema: {e}"))?;

    let _ = DB.set(Mutex::new(conn));
    Ok(())
}

fn with_conn<T>(f: impl FnOnce(&Connection) -> Result<T, rusqlite::Error>) -> Option<T> {
    let lock = DB.get()?;
    let conn = match lock.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    f(&conn).ok()
}

fn service_id(conn: &Connection, key: &str) -> Result<i64, rusqlite::Error> {
    conn.execute(
        "INSERT OR IGNORE INTO services (key) VALUES (?1)",
        params![key],
    )?;
    conn.query_row(
        "SELECT id FROM services WHERE key = ?1",
        params![key],
        |row| row.get(0),
    )
}

pub fn record_metric_10s(
    key: &str,
    ts: i64,
    cpu_cores: f32,
    ram_used_mb: f32,
    rx_kbps: f32,
    tx_kbps: f32,
) {
    let cpu_bps = (cpu_cores.max(0.0) * 10_000.0).round() as i64;
    let mem_kb = (ram_used_mb.max(0.0) * 1024.0).round() as i64;
    let net_rx_kb = rx_kbps.max(0.0).round() as i64;
    let net_tx_kb = tx_kbps.max(0.0).round() as i64;

    let _ = with_conn(|conn| {
        let sid = service_id(conn, key)?;
        conn.execute(
            "INSERT OR REPLACE INTO metrics_10s (service_id, ts, cpu_bps, mem_kb, net_rx_kb, net_tx_kb)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![sid, ts, cpu_bps, mem_kb, net_rx_kb, net_tx_kb],
        )?;
        Ok(())
    });
}

pub fn record_deployment(
    key: &str,
    ts: u64,
    commit: &str,
    image: &str,
    status: &str,
    duration_ms: u64,
    error: &str,
) {
    let _ = with_conn(|conn| {
        let sid = service_id(conn, key)?;
        conn.execute(
            "INSERT INTO deployments (service_id, ts, commit_sha, image, status, duration_ms, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![sid, ts as i64, commit, image, status, duration_ms as i64, error],
        )?;
        conn.execute(
            "DELETE FROM deployments WHERE service_id = ?1 AND id NOT IN (
                SELECT id FROM deployments WHERE service_id = ?1 ORDER BY id DESC LIMIT 15
             )",
            params![sid],
        )?;
        Ok(())
    });
}

pub fn query_deployments(key: &str) -> Option<Vec<DeploymentRecord>> {
    with_conn(|conn| {
        let sid = service_id(conn, key)?;
        let mut stmt = conn.prepare(
            "SELECT ts, commit_sha, image, status, duration_ms, error
             FROM deployments
             WHERE service_id = ?1
             ORDER BY id DESC
             LIMIT 15",
        )?;
        let rows = stmt.query_map(params![sid], |row| {
            Ok(DeploymentRecord {
                ts: row.get::<_, i64>(0)? as u64,
                commit: row.get(1)?,
                image: row.get(2)?,
                status: row.get(3)?,
                duration_ms: row.get::<_, i64>(4)? as u64,
                error: row.get(5)?,
            })
        })?;
        rows.collect()
    })
}

/// Rolls up the last 5 minutes from `metrics_10s` into `metrics_5m` and prunes expired rows.
pub fn rollup_and_prune(run_vacuum: bool) {
    let now = now_secs();
    let bucket_ts = (now / 300) * 300;
    let cutoff_10s = now - 86_400;      // 24 hours
    let cutoff_5m = now - 60 * 86_400;  // 60 days

    let _ = with_conn(|conn| {
        conn.execute(
            "INSERT OR REPLACE INTO metrics_5m
                (service_id, ts, cpu_avg, cpu_max, mem_kb, net_rx_kb, net_tx_kb, disk_mb)
             SELECT
                service_id,
                (ts / 300) * 300 AS bucket,
                CAST(AVG(cpu_bps) AS INTEGER),
                MAX(cpu_bps),
                CAST(AVG(mem_kb) AS INTEGER),
                CAST(AVG(net_rx_kb) AS INTEGER),
                CAST(AVG(net_tx_kb) AS INTEGER),
                0
             FROM metrics_10s
             WHERE ts >= ?1
             GROUP BY service_id, bucket",
            params![bucket_ts - 600],
        )?;
        conn.execute("DELETE FROM metrics_10s WHERE ts < ?1", params![cutoff_10s])?;
        conn.execute("DELETE FROM metrics_5m  WHERE ts < ?1", params![cutoff_5m])?;
        if run_vacuum {
            let _ = conn.execute_batch("PRAGMA incremental_vacuum(64);");
        }
        Ok(())
    });
}
