# vps-agent

A tiny, zero-trust Rust daemon for [DevPanel](https://github.com/your-org/devpanel) that runs natively under `systemd` on Linux VPS servers and manages standard Docker Compose stacks over Tailscale.

## Why a Native `systemd` Binary?

* **Ultra-lightweight:** Minimal dependencies (`tiny_http`, `serde`, `serde_json`, `toml`), no async runtime, no database — single static binary using only ~10–15 MB RAM.
* **Controls Docker from outside:** Runs `docker compose` directly against `/opt/apps/<project>/<service>/docker-compose.yml` without Docker-in-Docker or socket-mount complexity.
* **Zero lock-in:** Your services remain plain Docker Compose folders on disk.
* **Easy upgrades:** Swap the binary and restart the `systemd` unit in seconds.

---

## Security Defaults

* **Tailscale-only binding:** Refuses to start on wildcard addresses (`0.0.0.0`, `[::]`, `*`).
* **Strong Bearer auth:** Constant-time token comparison; refuses empty, placeholder (`CHANGE_ME*`), or short (`< 24` char) tokens at startup.
* **Strict input & file handling:** Validates project/service slugs (`a-z0-9-_`), caps `POST /services` bodies at 256 KB, executes `docker compose` without a shell, and writes `.env` files with `0600` permissions.
* **Hardened `systemd` unit:** Included [vps-agent.service](vps-agent.service) runs as non-root `deploy` with `NoNewPrivileges=true`, `ProtectSystem=strict`, `ProtectHome=true`, `PrivateTmp=true`, and an empty capability bounding set.

---

## Configuration

Copy `config.example.toml` to `/opt/vps-agent/config.toml` (or set `VPS_AGENT_CONFIG`) and lock permissions to `0600`:

```toml
bind_addr = "100.x.y.z:9100"
token = "<random-32-byte-hex-token>"
apps_dir = "/opt/apps"
```

## API Endpoints

All endpoints require `Authorization: Bearer <token>`.

| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/health` | Agent health, version, and host uptime |
| `GET` | `/system/info` | Hostname, OS, CPU, RAM, and disk stats |
| `GET` | `/services` | List Docker Compose stacks under `apps_dir` |
| `POST` | `/services` | Create (and optionally start) a stack |
| `POST` | `/services/:project/:service/start` | Run `docker compose up -d` |
| `POST` | `/services/:project/:service/stop` | Run `docker compose down` |
| `DELETE` | `/services/:project/:service` | Stop and remove a stack |
| `GET` | `/services/:project/:service/logs?tail=200` | Fetch container logs |

## Build

```bash
cargo build --release
```

For portable Linux builds (recommended in CI / GitHub Actions):

```bash
cargo build --release --target x86_64-unknown-linux-musl
```

## License

MIT License — free to use, modify, and distribute. See [LICENSE](LICENSE).
