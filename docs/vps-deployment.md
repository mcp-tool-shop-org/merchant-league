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
- `ufw` firewall allowing **only** `22/tcp`, `80/tcp`, and `443/tcp` (explicitly denying public access to `${STEWARD_PORT}/tcp`, default `8470/tcp`)
- `league-steward.service`, `league-steward-backup.service`, and `league-steward-backup.timer`

When both `/etc/caddy/env/merchant-league.env` and `/etc/merchant-league/league-steward.env` exist, `provision-ubuntu.sh` verifies that `STEWARD_PORT` matches across both files before updating `ufw` and validating `/etc/caddy/Caddyfile`. While `STEWARD_DOMAIN` remains `table.example.invalid`, `provision-ubuntu.sh` logs a warning and skips enabling/starting `caddy.service` so ACME issuance does not fail; once you set a real domain and re-run `provision-ubuntu.sh`, it reloads an already-active `caddy.service` or enables/starts it cleanly.

Edit both environment files to set your public hostname and desired table parameters, then re-run `provision-ubuntu.sh` so UFW, `/etc/caddy/Caddyfile`, and `caddy.service` pick up the updated `STEWARD_DOMAIN` and `STEWARD_PORT`:

```bash
sudo nano /etc/caddy/env/merchant-league.env
sudo nano /etc/merchant-league/league-steward.env
sudo bash deploy/vps/provision-ubuntu.sh
```

Keep `/etc/caddy/env/merchant-league.env` limited to `STEWARD_DOMAIN` and `STEWARD_PORT` (matching `/etc/merchant-league/league-steward.env`) so the `caddy` user never needs read access to `/etc/merchant-league/`.

> **Required VPS unit settings:** `league-steward.service`, `league-steward-backup.service`, `backup-wal.sh`, and `Caddyfile` require `STEWARD_BIND_HOST=127.0.0.1` (neither `Caddyfile` nor `league-steward healthcheck` / `ExecStartPost` brackets IPv6 `::1`), a numeric `STEWARD_PORT` in `1..65535` (default `8470`, validated by `ExecStartPre` and required by `ExecStartPost`), `STEWARD_DATA_DIR=/var/lib/merchant-league` (matching the systemd `WorkingDirectory`, `ReadWritePaths`, and `.shutdown-requested` sentinel paths), and readable `STEWARD_KEYRING_FILE` (`/etc/merchant-league/keyring.json`) and `STEWARD_TREASURY_FILE` (`/etc/merchant-league/treasury.json`) files. Keep these values set in `/etc/merchant-league/league-steward.env`.

---

## 4. Build & Install `/usr/local/bin/league-steward`

On a fresh Ubuntu/Debian VPS, install the C toolchain / OpenSSL development headers and Rust toolchain pinned by `rust-toolchain.toml` (`1.100.0`) before compiling:

```bash
sudo apt-get update && sudo apt-get install -y build-essential pkg-config libssl-dev
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
# Ensure the pinned toolchain in rust-toolchain.toml (1.100.0) is active:
rustup show
```

Build on the VPS (or on a matching Linux build host with `rust-toolchain.toml` Rust `1.100.0`):

```bash
cargo build --release -p league-steward --bin league-steward --locked
sudo install -m 0755 -o root -g root target/release/league-steward /usr/local/bin/league-steward
/usr/local/bin/league-steward --version
```

### Safe Binary Upgrade & Rollback

When upgrading `/usr/local/bin/league-steward` on an active table:

1. Stop the backup timer and daemon cleanly (waiting for any active backup unit to finish first):
   ```bash
   sudo systemctl stop league-steward-backup.timer
   sudo systemctl stop league-steward.service
   ```
2. Preserve the previous binary and take a manual pre-upgrade WAL snapshot (passing `REQUIRE_DB=1` so a missing database aborts loudly):
   ```bash
   sudo cp -p /usr/local/bin/league-steward /usr/local/bin/league-steward.prev
   sudo -u merchant-league REQUIRE_DB=1 /usr/local/bin/merchant-league-backup-wal.sh
   ```
3. Install the replacement binary and verify its version:
   ```bash
   sudo install -m 0755 -o root -g root target/release/league-steward /usr/local/bin/league-steward
   /usr/local/bin/league-steward --version
   ```
4. Run read-only `status` and `reconcile` checks before starting the daemon:
   ```bash
   sudo -u merchant-league /usr/local/bin/league-steward status --data-dir /var/lib/merchant-league
   sudo -u merchant-league /usr/local/bin/league-steward reconcile \
     --data-dir /var/lib/merchant-league \
     --keyring-file /etc/merchant-league/keyring.json \
     --treasury-file /etc/merchant-league/treasury.json
   ```
5. Restart `league-steward.service` and `league-steward-backup.timer`, then confirm `/v1/healthz`:
   ```bash
   sudo systemctl start league-steward.service
   sudo systemctl start league-steward-backup.timer
   curl -fsS "https://<your-domain>/v1/healthz"
   ```

To **roll back** if the new binary fails startup or health checks: stop `league-steward-backup.timer` and `league-steward.service`, restore `/usr/local/bin/league-steward.prev` over `/usr/local/bin/league-steward` (and restore the pre-upgrade WAL snapshot per Section 8 if on-disk state was modified), verify read-only `status` and `reconcile`, and start `league-steward.service` and `league-steward-backup.timer`.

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
  /usr/local/bin/league-steward healthcheck --url "http://127.0.0.1:${STEWARD_PORT:-8470}" --retries 240 --retry-delay-ms 1000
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

> **Startup & Phoenix timeout tuning:** Live XRPL Testnet qualification measured new-table bootstrap at `99.8s` and 3-Wave Phoenix wipe rehydration at `92.08s` (down from `198.89s` prior to HTTP keep-alive and expanded-ledger caching; see `docs/receipts/phase4a-testnet-qualification-2026-11-30/README.md`). `league-steward.service` therefore sets `ExecStartPost` `--retries 240 --retry-delay-ms 1000` (`240s` readiness window) under `TimeoutStartSec=300s`, and bounds permanent failure loops via `[Unit]` `StartLimitIntervalSec=120s` / `StartLimitBurst=5` and `RestartPreventExitStatus=1`. If Testnet RPC congestion or larger tables push startup past `240s`, raise `--retries` and `TimeoutStartSec=` together via a systemd override (`sudo systemctl edit league-steward.service`).

Verify readiness locally, through Caddy 2 HTTPS, and with an initial WAL backup smoke test:

```bash
/usr/local/bin/league-steward healthcheck --url "http://127.0.0.1:${STEWARD_PORT:-8470}"
sudo -u merchant-league /usr/local/bin/league-steward status --data-dir /var/lib/merchant-league
curl -fsS "https://<your-domain>/v1/healthz"
sudo systemctl is-active league-steward-backup.timer
sudo systemctl start league-steward-backup.service
ls -ld /var/backups/merchant-league/steward-*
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

> **Parameter parity:** Every `--seat` index and `--preset` value passed to `league-tui --join` or `league-relay --join` must match `STEWARD_HUMAN_SEATS` (0-based human seat indices) and `STEWARD_PRESET` (`season` or `live-club`) configured in `/etc/merchant-league/league-steward.env`.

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
- **Automated hourly backups:** `league-steward-backup.timer` runs `/usr/local/bin/merchant-league-backup-wal.sh`, writing verified snapshots to `/var/backups/merchant-league/steward-<UTC>/`. Retention defaults to `STEWARD_BACKUP_RETENTION_DAYS=14`, always preserving at least `MIN_SNAPSHOTS=5` newest valid snapshots regardless of age and capping total snapshots at `MAX_SNAPSHOTS=168`. Before initial bootstrap (`meta.json` absent and `REQUIRE_DB=0`), a missing `steward.sqlite3` logs `PRE_BOOTSTRAP_NO_DB` and exits `0`; once `meta.json` exists (or `REQUIRE_DB=1`), a missing `steward.sqlite3` fails loudly with `exit 1`.
- **Backup freshness & failure alerting:** Verify timer health, recent journal runs, and newest snapshot age regularly, and optionally attach an `OnFailure=` unit drop-in (`sudo systemctl edit league-steward-backup.service` with `[Unit]\nOnFailure=<your-alert-unit>@%n.service`):
  ```bash
  systemctl status league-steward-backup.timer
  journalctl -u league-steward-backup -n 20 --no-pager
  find /var/backups/merchant-league -mindepth 1 -maxdepth 1 -type d -name 'steward-*' -printf '%T@ %Tc %p\n' | sort -rn | head -n 5
  ```
- **Seed backups (separate & encrypted):** Back up `/etc/merchant-league/keyring.json` and `/etc/merchant-league/treasury.json` separately in an encrypted vault — never mix them into plain `/var/backups/merchant-league/` archives.

### Troubleshooting Quick Reference

| Symptom / Status | Likely Cause | Diagnostic & Fix |
|---|---|---|
| `league-steward.service` fails with `ExecStartPre` exit `1` | Missing `keyring.json` (skipped Section 6 bootstrap), `treasury.json` / `keyring.json` created as `root` instead of `merchant-league`, or invalid `STEWARD_BIND_HOST` / `STEWARD_DATA_DIR` / `STEWARD_PORT` | Inspect `journalctl -u league-steward -n 50 --no-pager`. Fix ownership with `sudo chown merchant-league:merchant-league /etc/merchant-league/*.json && sudo chmod 0600 /etc/merchant-league/*.json`; create `treasury.json` via Section 5 `preflight` or `keyring.json` via Section 6 bootstrap; or align `/etc/merchant-league/league-steward.env` and `/etc/caddy/env/merchant-league.env` then re-run `sudo bash deploy/vps/provision-ubuntu.sh`. |
| `systemctl status` shows `start-limit-hit` after `NeedsAction` | Interrupted in-flight transaction or persistent startup failure tripped `StartLimitBurst=5` (`120s`) | Run read-only `status` and `reconcile`, apply recovery with `sudo -u merchant-league /usr/local/bin/league-steward reconcile --data-dir /var/lib/merchant-league --keyring-file /etc/merchant-league/keyring.json --treasury-file /etc/merchant-league/treasury.json --apply`, clear the systemd limit via `sudo systemctl reset-failed league-steward.service`, then `sudo systemctl start league-steward.service`. |
| `/v1/healthz` returns `"degraded": true` or `503 Service Unavailable` | `"degraded": true` means repeated background XRPL Testnet RPC or `drand` poll errors (`last_poll_error`); `503` means request timeout (`20s`), max concurrent handlers (`8`), or active shutdown | Check `curl -fsS "https://<your-domain>/v1/healthz"` (`last_poll_error`) and `journalctl -u league-steward -n 100 --no-pager`. Verify clock sync (`timedatectl status` within `±60s`) and Testnet/drand connectivity (`sudo -u merchant-league /usr/local/bin/league-steward preflight --treasury-file /etc/merchant-league/treasury.json --prewarm-xrp 0`). If `503` persists, check `systemctl status league-steward.service` and restart if wedged. |
| `backup-wal.sh` or `league-steward-backup.service` fails | Missing DB post-bootstrap, low disk space, invalid `STEWARD_BACKUP_DIR`, or failed `PRAGMA integrity_check;` | Check `journalctl -u league-steward-backup -n 30 --no-pager` and `df -h /var/backups/merchant-league`. Verify source DB health via `sudo -u merchant-league sqlite3 /var/lib/merchant-league/steward.sqlite3 "PRAGMA integrity_check;"` and `sudo -u merchant-league /usr/local/bin/league-steward status --data-dir /var/lib/merchant-league`. |
| Caddy ACME / TLS fails or `caddy.service` is inactive | `STEWARD_DOMAIN` still `table.example.invalid`, DNS `A`/`AAAA` not pointing to VPS, or ports `80`/`443` blocked | Verify DNS (`dig +short <your-domain>`), firewall (`sudo ufw status` allows `80/tcp` and `443/tcp`), and `/etc/caddy/env/merchant-league.env`, then run `sudo caddy validate --config /etc/caddy/Caddyfile`, `sudo bash deploy/vps/provision-ubuntu.sh`, and `journalctl -u caddy -n 50 --no-pager`. |

### Restoring from a WAL Backup

1. Verify the candidate snapshot's integrity and ownership/permissions (`merchant-league:merchant-league`, mode `0640`/`0750`):
   ```bash
   BACKUP_SRC="/var/backups/merchant-league/steward-<STAMP>"
   sudo -u merchant-league test -f "$BACKUP_SRC/steward.sqlite3" \
     && [ "$(sudo -u merchant-league sqlite3 "$BACKUP_SRC/steward.sqlite3" "PRAGMA integrity_check;")" = "ok" ]
   ls -la "$BACKUP_SRC"
   ```
2. Stop `league-steward-backup.timer` (waiting for any active `league-steward-backup.service` run to finish) **before** stopping `league-steward.service` so an hourly backup cannot race with file replacement:
   ```bash
   sudo systemctl stop league-steward-backup.timer
   while systemctl is-active --quiet league-steward-backup.service; do sleep 1; done
   sudo systemctl stop league-steward.service
   ```
3. Archive or remove stale `steward.sqlite3*` **and** `archivist.json`, `reserve-pool.json`, and `meta.json` in `/var/lib/merchant-league/` so older SQLite state is never paired with newer JSON files, then copy the verified snapshot into `/var/lib/merchant-league/`:
   ```bash
   sudo -u merchant-league rm -f \
     /var/lib/merchant-league/steward.sqlite3* \
     /var/lib/merchant-league/archivist.json \
     /var/lib/merchant-league/reserve-pool.json \
     /var/lib/merchant-league/meta.json
   sudo -u merchant-league cp -p "$BACKUP_SRC"/* /var/lib/merchant-league/
   ```
4. Run read-only `status` and `reconcile` checks before starting the daemon:
   ```bash
   sudo -u merchant-league /usr/local/bin/league-steward status --data-dir /var/lib/merchant-league
   sudo -u merchant-league /usr/local/bin/league-steward reconcile \
     --data-dir /var/lib/merchant-league \
     --keyring-file /etc/merchant-league/keyring.json \
     --treasury-file /etc/merchant-league/treasury.json
   ```
5. Start `league-steward.service`, confirm `/v1/healthz`, and restart `league-steward-backup.timer`:
   ```bash
   sudo systemctl start league-steward.service
   curl -fsS "https://<your-domain>/v1/healthz"
   sudo systemctl start league-steward-backup.timer
   ```

---

## 9. Automatic Testnet Wipe Recovery (3-Wave Phoenix)

Public XRPL Testnet resets periodically. On restart (or after a reset is detected), `league-steward serve`:

1. Opens `/var/lib/merchant-league/steward.sqlite3` and runs `reconcile_on_startup`.
2. Detects the reset (`WIPE_AUTHORITY_MISSING`, `WIPE_LEDGER_REWIND`, or `WIPE_GENESIS_CHANGED`) before emitting any mutation.
3. Automatically executes 3-Wave Phoenix Rehydration (`rehydrate_if_wiped`) from `archivist.json` and `/etc/merchant-league/keyring.json`, recreating Authority flags, tickets, domains, credentials, delegations, per-seat outer-signed trust lines, exact milli-unit balances, open native escrows, open checks, and `OracleSet` prices.
4. Persists the updated `archivist.json` + `reserve-pool.json` atomically, restores `StewardTableCoordinator` with **zero turn-timer resets**, and emits `{"event":"phoenix_rehydrated",...}`.

If the Master Treasury itself was wiped during a Testnet reset, run `sudo -u merchant-league /usr/local/bin/league-steward preflight --treasury-file /etc/merchant-league/treasury.json --prewarm-xrp 400` first so the recovered `treasury.json` retains `0600` `merchant-league:merchant-league` ownership before starting `league-steward.service`.

### Post-Reset & Post-Phoenix Operator Verification

After a Testnet wipe and automatic Phoenix rehydration, verify all three checks before resuming normal monitoring:

1. **Confirm Phoenix rehydration event in journald:**
   ```bash
   journalctl -u league-steward -n 100 --no-pager | grep phoenix_rehydrated
   ```
2. **Verify `/v1/healthz` turn continuity and cleared degradation:** confirm `"degraded": false` and that `"turn"` matches the pre-reset turn (confirming zero turn-timer resets):
   ```bash
   curl -fsS "https://<your-domain>/v1/healthz"
   ```
3. **Run the post-reset amendment alignment check** (see `docs/design-v2.md` line 375): re-run `league-steward preflight` and verify via read-only `feature` RPC against Testnet (`https://s.altnet.rippletest.net:51234`) that all 9 required protocol features (`BatchV1_1`, `PermissionDelegationV1_1`, `PriceOracle`, `TokenEscrow`, `PermissionedDEX`, `Credentials`, `Checks`, `Clawback`, and `TicketBatch`) remain active after the Testnet reset:
   ```bash
   sudo -u merchant-league /usr/local/bin/league-steward preflight \
     --treasury-file /etc/merchant-league/treasury.json \
     --prewarm-xrp 400
   curl -fsS -X POST https://s.altnet.rippletest.net:51234 \
     -H 'Content-Type: application/json' \
     -d '{"method":"feature","params":[{}]}' | head -c 4096
   ```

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
