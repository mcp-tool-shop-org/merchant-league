# Production Linux VPS + Caddy 2 Auto-TLS Deployment Runbook

Host a live Merchant League **Game Mode** table (`league-steward`) on an Ubuntu 24.04 or Debian 12 Linux VPS behind **Caddy 2 Auto-TLS**.

> **Testnet only:** Merchant League Game Mode connects strictly to the public XRPL Testnet (`network_id == 1`) using Testnet faucet XRP only. There is no real money and no path to Mainnet.

---

## 1. Architecture & Trust Boundaries

```text
Remote players (`league-tui --join` / `league-relay --join`)
        │  HTTPS :443 (TLS 1.2/1.3, HSTS, 64 KiB body cap, X-Game-Signature redacted in logs)
        ▼
   Caddy 2 (:80 redirect, :443 Auto-TLS)
        │  Loopback HTTP 127.0.0.1:8470 only (180s read timeout for live XRPL turn sweeps)
        ▼
league-steward serve (systemd sandboxed as `merchant-league:merchant-league`)
  ├── /var/lib/merchant-league/    (0750: steward.sqlite3 WAL, archivist.json, reserve-pool.json, meta.json)
  └── /etc/merchant-league/        (0700: keyring.json, treasury.json, league-steward.env — 0600, NEVER in WAL backups)
```

- **Fail-closed loopback bind:** `league-steward serve` refuses any non-loopback `--bind-host` (`0.0.0.0`, `::`, LAN, or public IP). Caddy 2 owns public TLS termination on `:443`.
- **Fail-closed secret containment:** `league-steward` refuses `--keyring-file` or `--treasury-file` inside `--data-dir` or any git repository so XRPL Ed25519 seeds never co-locate with SQLite WAL backups or version control.
- **Kernel-enforced backup isolation:** `league-steward-backup.service` runs with `InaccessiblePaths=/etc/merchant-league` and snapshots SQLite online via `sqlite3 "$DB" ".backup '$DEST_DB'"`.

---

## 2. VPS Prerequisites & DNS

- **OS:** Ubuntu 24.04 LTS or Debian 12 (x86_64 or arm64).
- **Sizing:** 1–2 vCPU, 1–2 GiB RAM, 20 GiB SSD (SQLite WAL is truncated between turns via `PRAGMA wal_checkpoint(TRUNCATE)`).
- **DNS:** Point an `A` (and optional `AAAA`) record for your chosen hostname (e.g. `table.example.invalid`) to the VPS public IP before starting Caddy 2 so ACME Auto-TLS can issue a certificate on `:80`/`:443`.
- **Clock sync:** `provision-ubuntu.sh` enables `systemd-timesyncd` so the VPS stays within the `±60s` Ed25519 read-authentication timestamp window.

---

## 3. Provision the Host

From a checkout of this repository on the VPS:

```bash
sudo bash deploy/vps/provision-ubuntu.sh
```

The script is idempotent and configures:
- System user/group `merchant-league:merchant-league`
- `/var/lib/merchant-league` (`0750`), `/var/backups/merchant-league` (`0750`), `/etc/merchant-league` (`0700`)
- Official Caddy 2 Debian package + `/etc/caddy/Caddyfile` + `caddy validate`
- `systemd-timesyncd` NTP synchronization
- `ufw` firewall allowing **only** `22/tcp`, `80/tcp`, and `443/tcp` (explicitly denying public `8470/tcp`)
- `league-steward.service`, `league-steward-backup.service`, and `league-steward-backup.timer`

Edit both environment files to set your public hostname and desired table parameters:

```bash
sudo nano /etc/caddy/env/merchant-league.env
sudo nano /etc/merchant-league/league-steward.env
```

Keep `/etc/caddy/env/merchant-league.env` limited to `STEWARD_DOMAIN` and `STEWARD_PORT` so the `caddy` user never needs read access to `/etc/merchant-league/`.

> **Required VPS unit settings:** `league-steward.service`, `league-steward-backup.service`, `backup-wal.sh`, and `Caddyfile` require `STEWARD_BIND_HOST=127.0.0.1` (neither `Caddyfile` nor `league-steward healthcheck` / `ExecStartPost` brackets IPv6 `::1`), a non-empty `STEWARD_PORT` (default `8470`, required by `league-steward.service` `ExecStartPre`/`ExecStartPost`), and `STEWARD_DATA_DIR=/var/lib/merchant-league` (matching the systemd `WorkingDirectory`, `ReadWritePaths`, and `.shutdown-requested` sentinel paths). Keep these values set in `/etc/merchant-league/league-steward.env`.

---

## 4. Build & Install `/usr/local/bin/league-steward`

Build on the VPS (or on a matching Linux build host with `rust-toolchain.toml` Rust `1.100.0`):

```bash
cargo build --release -p league-steward --bin league-steward --locked
sudo install -m 0755 -o root -g root target/release/league-steward /usr/local/bin/league-steward
/usr/local/bin/league-steward --version
```

---

## 5. Run Testnet Preflight & Pre-Warm Master Treasury

Before opening a table, verify public XRPL Testnet (`network_id == 1`), all 8 required amendments, League of Entropy `drand quicknet` relays, and pre-warm the Master Treasury to `400` Testnet XRP:

```bash
sudo -u merchant-league /usr/local/bin/league-steward preflight \
  --treasury-file /etc/merchant-league/treasury.json \
  --prewarm-xrp 400
```

Expected output is a secret-free JSON report with `"status": "ok"`, `"network_id": 1`, `8` enabled amendments, `"drand_relays_ok" >= 1`, and a `0600` `/etc/merchant-league/treasury.json` file.

---

## 6. Bootstrap Table & Start Services

`league-steward.service` mounts `/etc/merchant-league` read-only (`ReadOnlyPaths=/etc/merchant-league`) for runtime hardening. On a **brand-new table** whose `/etc/merchant-league/keyring.json` does not exist yet, run a one-time bootstrap pass as `merchant-league` (using `--stop-file` or Ctrl-C once `"event": "table_ready"` prints) so `keyring.json` (`0600`), `steward.sqlite3`, `archivist.json`, `reserve-pool.json`, and `meta.json` are initialized cleanly:

```bash
sudo -u merchant-league bash -c '
  set -euo pipefail
  STOP_FILE=/var/lib/merchant-league/.bootstrap-done
  PID=""
  cleanup() {
    if [ -n "$PID" ] && kill -0 "$PID" 2>/dev/null; then
      kill "$PID" 2>/dev/null || true
      wait "$PID" 2>/dev/null || true
    fi
    rm -f "$STOP_FILE"
  }
  trap cleanup EXIT
  rm -f "$STOP_FILE"
  set -a
  source /etc/merchant-league/league-steward.env
  set +a
  /usr/local/bin/league-steward serve --stop-file "$STOP_FILE" &
  PID=$!
  /usr/local/bin/league-steward healthcheck --url "http://127.0.0.1:${STEWARD_PORT:-8470}" --retries 180 --retry-delay-ms 1000
  touch "$STOP_FILE"
  wait "$PID"
'
```

Now enable and start `league-steward`, `caddy`, and the hourly WAL backup timer:

```bash
sudo systemctl enable --now league-steward.service
sudo systemctl enable caddy.service && sudo systemctl restart caddy.service
sudo systemctl enable --now league-steward-backup.timer
```

Verify readiness locally and through Caddy 2 HTTPS:

```bash
/usr/local/bin/league-steward healthcheck --url "http://127.0.0.1:${STEWARD_PORT:-8470}"
sudo -u merchant-league /usr/local/bin/league-steward status --data-dir /var/lib/merchant-league
curl -fsS "https://<your-domain>/v1/healthz"
```

---

## 7. Player `--join` Commands

Human seats connect with `league-tui`:

```bash
league-tui --join https://<your-domain> --seat 0 --preset season --save-dir ./saves-seat0
league-tui --join https://<your-domain> --seat 1 --preset season --save-dir ./saves-seat1
```

Disclosed `SEAT_AI_SYNDICATE` seats connect with `league-relay`:

```bash
league-relay --join https://<your-domain> --seat 2 --preset season --save-dir ./saves-seat2
league-relay --join https://<your-domain> --seat 3 --preset season --save-dir ./saves-seat3
```

Each player's Ed25519 session key lives solely in their own local `<save-dir>/.league/` directory.

---

## 8. Monitoring, WAL Backups & Restore

- **Readiness probe (`GET /v1/healthz`):** Unauthenticated JSON (`TableHealthStatus`) carrying strictly public operational state (`status`, `network_id`, `table_id`, `turn`, `phase`, `completed`, `seats_joined`, `seat_count`) plus degradation telemetry (`degraded`, `consecutive_poll_errors`, and optional scrubbed `last_poll_error` when `degraded == true`) — zero secrets, zero private seat observations. While background poll/settlement ticks hit transient RPC or `drand` errors, `/v1/healthz` remains responsive (`200 OK`, `degraded: true`) as long as the coordinator loop is pumping; if request dispatch stalls past `response_timeout` (`20s` default), exceeds max concurrent handlers (`8` default), or the server is shutting down, HTTP routes including `/v1/healthz` return `503 Service Unavailable` with `Retry-After: 1`.
- **SQLite WAL status:** `sudo -u merchant-league /usr/local/bin/league-steward status --data-dir /var/lib/merchant-league`
- **5-step crash reconciliation (`reconcile`):** If `serve` halts fail-closed on an interrupted in-flight transaction (`NeedsAction`), audit SQLite WAL and XRPL ledger state read-only first, then pass `--apply` to execute idempotent resubmission (`ResubmitExistingBlob`) and Step-5 turn completion before restarting `league-steward.service`:
  ```bash
  sudo -u merchant-league /usr/local/bin/league-steward reconcile \
    --data-dir /var/lib/merchant-league \
    --keyring-file /etc/merchant-league/keyring.json \
    --treasury-file /etc/merchant-league/treasury.json
  # Once verified, apply idempotent recovery:
  sudo -u merchant-league /usr/local/bin/league-steward reconcile \
    --data-dir /var/lib/merchant-league \
    --keyring-file /etc/merchant-league/keyring.json \
    --treasury-file /etc/merchant-league/treasury.json \
    --apply
  ```
- **Service logs:** `journalctl -u league-steward -f` (structured JSON lines, secret-scrubbed).
- **Caddy access logs:** `/var/log/caddy/merchant-league-access.log` (`X-Game-Signature` redacted to `[REDACTED]`).
- **Automated hourly backups:** `league-steward-backup.timer` runs `/usr/local/bin/merchant-league-backup-wal.sh`, writing verified snapshots to `/var/backups/merchant-league/steward-<UTC>/` with 14-day retention.
- **Seed backups (separate & encrypted):** Back up `/etc/merchant-league/keyring.json` and `/etc/merchant-league/treasury.json` separately in an encrypted vault — never mix them into plain `/var/backups/merchant-league/` archives.

### Restoring from a WAL Backup

```bash
BACKUP_SRC="/var/backups/merchant-league/steward-<STAMP>"
if sudo -u merchant-league test -f "$BACKUP_SRC/steward.sqlite3" \
  && [ "$(sudo -u merchant-league sqlite3 "$BACKUP_SRC/steward.sqlite3" "PRAGMA integrity_check;")" = "ok" ]; then
  sudo systemctl stop league-steward.service
  sudo -u merchant-league rm -f /var/lib/merchant-league/steward.sqlite3*
  sudo -u merchant-league cp -p "$BACKUP_SRC"/* /var/lib/merchant-league/
  sudo systemctl start league-steward.service
else
  echo "Restore aborted: missing or corrupt backup at $BACKUP_SRC/steward.sqlite3" >&2
fi
```

---

## 9. Automatic Testnet Wipe Recovery (3-Wave Phoenix)

Public XRPL Testnet resets periodically. On restart (or after a reset is detected), `league-steward serve`:

1. Opens `/var/lib/merchant-league/steward.sqlite3` and runs `reconcile_on_startup`.
2. Detects the reset (`WIPE_AUTHORITY_MISSING`, `WIPE_LEDGER_REWIND`, or `WIPE_GENESIS_CHANGED`) before emitting any mutation.
3. Automatically executes 3-Wave Phoenix Rehydration (`rehydrate_if_wiped`) from `archivist.json` and `/etc/merchant-league/keyring.json`, recreating Authority flags, tickets, domains, credentials, delegations, per-seat outer-signed trust lines, exact milli-unit balances, open native escrows, open checks, and `OracleSet` prices.
4. Persists the updated `archivist.json` + `reserve-pool.json` atomically, restores `StewardTableCoordinator` with **zero turn-timer resets**, and emits `{"event":"phoenix_rehydrated",...}`.

If the Master Treasury itself was wiped during a Testnet reset, run `sudo -u merchant-league /usr/local/bin/league-steward preflight --treasury-file /etc/merchant-league/treasury.json --prewarm-xrp 400` first so the recovered `treasury.json` retains `0600` `merchant-league:merchant-league` ownership before starting `league-steward.service`.

---

## 10. End-of-Season Cleanup & Account Recycling

Once a season closes (`"completed": true` on `/v1/healthz`), stop the daemon, optionally preview the ordered 3-Wave Season Cleanup plan with `--dry-run` (JSON output with zero XRPL transactions signed or submitted), and run cleanup (`0` `AccountDelete` calls — seat accounts are cleaned and recycled cleanly for the next season, retaining a configurable `--recycle-buffer-xrp <u64>` liquid XRP buffer per account, default `2`):

```bash
sudo systemctl stop league-steward.service
sudo -u merchant-league /usr/local/bin/league-steward cleanup \
  --data-dir /var/lib/merchant-league \
  --keyring-file /etc/merchant-league/keyring.json \
  --treasury-file /etc/merchant-league/treasury.json \
  --dry-run

sudo -u merchant-league /usr/local/bin/league-steward cleanup \
  --data-dir /var/lib/merchant-league \
  --keyring-file /etc/merchant-league/keyring.json \
  --treasury-file /etc/merchant-league/treasury.json \
  --recycle-buffer-xrp 2
```

This cancels expired escrows and seat-signed checks (Wave 1), deletes credentials, oracles, permissioned domains, and Standing Regent delegations (Wave 2), zeroes IOU trust lines via `Clawback` and sweeps excess liquid Testnet XRP from seats, Regents, and Steward back to the Master Treasury while preserving the `2 XRP` recycle buffer (Wave 3). To start the next season on the same recycled seat accounts, archive only the files inside `/var/lib/merchant-league/` (preserving the directory itself and its `0750` `merchant-league:merchant-league` ownership/permissions), bump `STEWARD_TABLE_ID` in `/etc/merchant-league/league-steward.env`, and run `sudo systemctl start league-steward.service` directly to initialize the new season while keeping `/etc/merchant-league/keyring.json` intact (no one-time bootstrap pass is needed because `keyring.json` already exists).
