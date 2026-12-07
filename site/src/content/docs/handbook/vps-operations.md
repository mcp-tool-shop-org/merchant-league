---
title: VPS Steward operations
description: Provision, bootstrap, monitor, reconcile, back up, and recycle a live Merchant League Game Mode table on Linux behind Caddy 2 Auto-TLS.
sidebar:
  order: 7
---

:::caution[Testnet only]
`league-steward` connects strictly to the public XRPL **Testnet** (`network_id = 1`) or a private Docker stand-alone `xrpld` node, using Testnet faucet XRP only. There is no real money and no path to Mainnet.
:::

## Architecture & secret containment

```text
Remote seats (`league-tui --join` / `league-relay --join`)
        │  HTTPS :443 (TLS 1.2/1.3, HSTS, 64 KiB body cap, X-Game-Signature redacted in logs)
        ▼
   Caddy 2 (:80 redirect, :443 Auto-TLS)
        │  Loopback HTTP 127.0.0.1:8470 only (180 s Caddy request read timeout; systemd startup allows 300s)
        ▼
league-steward serve (systemd sandboxed as `merchant-league:merchant-league`)
  ├── /var/lib/merchant-league/    (0750: steward.sqlite3 WAL, archivist.json, reserve-pool.json, meta.json)
  └── /etc/merchant-league/        (0700: keyring.json, treasury.json, league-steward.env — 0600, NEVER in WAL backups)
```

Three kernel- and code-enforced boundaries keep secrets out of logs, backups, and public HTTP responses:

- **Loopback-only listener:** `league-steward serve` refuses any non-loopback `--bind-host` (`0.0.0.0`, `::`, LAN, or public IP). Caddy 2 terminates public TLS on `:443`.
- **Separate key directory:** `league-steward` refuses `--keyring-file` or `--treasury-file` inside `--data-dir` or any git repository so Ed25519 seeds never enter SQLite WAL backups or source control.
- **Backup sandboxing:** `league-steward-backup.service` runs with `InaccessiblePaths=/etc/merchant-league` and snapshots SQLite online via `sqlite3 "$DB" ".backup '$DEST_DB'"` followed by `PRAGMA integrity_check;`.

## 1. Provision Ubuntu 24.04 or Debian 12

Point your domain's `A` (and optional `AAAA`) DNS record to the VPS IP first so ACME Auto-TLS can issue a certificate, then run the idempotent host provisioner from a repository checkout:

```bash
sudo bash deploy/vps/provision-ubuntu.sh
```

`provision-ubuntu.sh` creates the `merchant-league` system user, `/var/lib/merchant-league` (`0750`), `/var/backups/merchant-league` (`0750`), and `/etc/merchant-league` (`0700`), verifies the official Caddy Cloudsmith PGP key fingerprint (`CADDY_EXPECTED_PGP_FPR`), configures `systemd-timesyncd` (keeping clock skew inside the `±60 s` Ed25519 read-auth window), locks `ufw` to `22/tcp`, `80/tcp`, and `443/tcp`, and installs `league-steward.service` plus `league-steward-backup.{service,timer}`.

Edit `/etc/caddy/env/merchant-league.env` (`STEWARD_DOMAIN`, `STEWARD_PORT`) and `/etc/merchant-league/league-steward.env` (keeping `STEWARD_BIND_HOST=127.0.0.1` and `STEWARD_DATA_DIR=/var/lib/merchant-league`), then build and install the binary:

```bash
cargo build --release -p league-steward --bin league-steward --locked
sudo install -m 0755 -o root -g root target/release/league-steward /usr/local/bin/league-steward
```

## 2. Preflight & Master Treasury pre-warm

Verify public XRPL Testnet (`network_id = 1`), all 8 required XRPL amendments, and League of Entropy `drand quicknet` relays while pre-warming the `0600` Master Treasury to `400` Testnet XRP:

```bash
sudo -u merchant-league /usr/local/bin/league-steward preflight \
  --treasury-file /etc/merchant-league/treasury.json \
  --prewarm-xrp 400
```

## 3. First-table bootstrap & starting services

Because `league-steward.service` mounts `/etc/merchant-league` read-only (`ReadOnlyPaths=/etc/merchant-league`) during normal play, run a one-time bootstrap pass as `merchant-league` whenever `/etc/merchant-league/keyring.json` does not exist yet, using `--stop-file` for a clean drain once `healthcheck` turns green:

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

`league-steward.service` uses the same `--retries 240 --retry-delay-ms 1000` (`240 s` readiness window) inside `TimeoutStartSec=300s` so slow Testnet initialization or wipe recovery is never cut short. Then enable and start the daemon, Caddy 2, and the hourly WAL backup timer:

```bash
sudo systemctl enable --now league-steward.service
sudo systemctl enable caddy.service && sudo systemctl restart caddy.service
sudo systemctl enable --now league-steward-backup.timer
```

## 4. Health checks, SQLite WAL status & crash reconciliation

- **Public readiness probe (`GET /v1/healthz`):** `curl -fsS "https://<your-domain>/v1/healthz"` (or `league-steward healthcheck --url "http://127.0.0.1:${STEWARD_PORT:-8470}"`) returns secret-free JSON (`status`, `network_id`, `table_id`, `turn`, `phase`, `completed`, `seats_joined`, `seat_count`, `degraded`, `consecutive_poll_errors`, and optional `last_poll_error`) and stays responsive even while background XRPL settlement retries transient network errors.
- **Offline SQLite WAL inspection:** `sudo -u merchant-league /usr/local/bin/league-steward status --data-dir /var/lib/merchant-league` prints persisted table metadata, `tx_intents`, and `wal_warnings`.
- **5-step ledger reconciliation (`reconcile`):** If `serve` halts fail-closed on an interrupted in-flight transaction (`NeedsAction`), confirm `league-steward.service` is stopped so SQLite WAL has a single writer, inspect the live SQLite + XRPL state read-only first, then apply idempotent resubmission / Step-5 turn completion before restarting:
  ```bash
  sudo systemctl stop league-steward.service
  sudo -u merchant-league /usr/local/bin/league-steward reconcile \
    --data-dir /var/lib/merchant-league \
    --keyring-file /etc/merchant-league/keyring.json \
    --treasury-file /etc/merchant-league/treasury.json

  # Once verified, apply idempotent ResubmitExistingBlob / Step-5 TurnCompleted recovery:
  sudo -u merchant-league /usr/local/bin/league-steward reconcile \
    --data-dir /var/lib/merchant-league \
    --keyring-file /etc/merchant-league/keyring.json \
    --treasury-file /etc/merchant-league/treasury.json \
    --apply

  sudo systemctl start league-steward.service
  curl -fsS "https://<your-domain>/v1/healthz"
  ```
- **Graceful drain (`--stop-file` / `SIGTERM`):** `systemctl stop league-steward.service` (or touching `--stop-file`) finishes any active poll step cleanly and checkpoints the SQLite WAL (`PRAGMA wal_checkpoint(TRUNCATE)`) before exiting.

## 5. Backups, restore & automatic 3-Wave Phoenix wipe recovery

- **Hourly online WAL backups:** `league-steward-backup.timer` writes verified snapshots to `/var/backups/merchant-league/steward-<UTC>/` (`14`-day default retention; `STEWARD_BACKUP_RETENTION_DAYS=14`, keeping at least `5` newest snapshots). Keep encrypted backups of `/etc/merchant-league/{keyring,treasury}.json` strictly separate.
- **Restoring from a WAL backup:**
  1. Verify the snapshot files and SQLite integrity before touching the live data directory:
     ```bash
     BACKUP_SRC="/var/backups/merchant-league/steward-<STAMP>"
     sudo -u merchant-league test -f "$BACKUP_SRC/steward.sqlite3" \
       && [ "$(sudo -u merchant-league sqlite3 "$BACKUP_SRC/steward.sqlite3" "PRAGMA integrity_check;")" = "ok" ]
     ls -la "$BACKUP_SRC"
     ```
  2. Stop `league-steward-backup.timer` (waiting for any active backup job to finish) **before** stopping `league-steward.service` so an hourly snapshot cannot race with file replacement:
     ```bash
     sudo systemctl stop league-steward-backup.timer
     while systemctl is-active --quiet league-steward-backup.service; do sleep 1; done
     sudo systemctl stop league-steward.service
     ```
  3. Remove or archive stale `steward.sqlite3`, `steward.sqlite3-wal`, `steward.sqlite3-shm`, and stale JSON sidecars (`archivist.json`, `reserve-pool.json`, `meta.json`) in `/var/lib/merchant-league/`, then restore the verified snapshot files while keeping `merchant-league:merchant-league` ownership (`0750` dir / `0640` files):
     ```bash
     sudo -u merchant-league rm -f \
       /var/lib/merchant-league/steward.sqlite3* \
       /var/lib/merchant-league/archivist.json \
       /var/lib/merchant-league/reserve-pool.json \
       /var/lib/merchant-league/meta.json
     sudo -u merchant-league cp -p "$BACKUP_SRC"/* /var/lib/merchant-league/
     ```
  4. Verify persisted state with `status` and read-only `reconcile`:
     ```bash
     sudo -u merchant-league /usr/local/bin/league-steward status --data-dir /var/lib/merchant-league
     sudo -u merchant-league /usr/local/bin/league-steward reconcile \
       --data-dir /var/lib/merchant-league \
       --keyring-file /etc/merchant-league/keyring.json \
       --treasury-file /etc/merchant-league/treasury.json
     ```
  5. Restart the service and backup timer, and confirm `/v1/healthz`:
     ```bash
     sudo systemctl start league-steward.service
     curl -fsS "https://<your-domain>/v1/healthz"
     sudo systemctl start league-steward-backup.timer
     ```
- **Automatic Testnet wipe recovery (3-Wave Phoenix):** Whenever the public XRPL Testnet resets (`WIPE_AUTHORITY_MISSING`, `WIPE_LEDGER_REWIND`, or `WIPE_GENESIS_CHANGED`), `league-steward serve` automatically rehydrates Authority flags, tickets, domains, credentials, Standing Regent delegations, trust lines, exact milli-unit balances, open escrows/checks, and `OracleSet` prices from `archivist.json` + `keyring.json` with zero turn-timer resets. Rehydration takes over a minute on Testnet (`~92 s` in qualification; `league-steward.service` allows `TimeoutStartSec=300s` with `healthcheck --retries 240 --retry-delay-ms 1000`), so allow the full `300s` / `240`-retry window to complete rather than killing an active restart. If the Master Treasury itself was wiped, re-run `sudo -u merchant-league /usr/local/bin/league-steward preflight --treasury-file /etc/merchant-league/treasury.json --prewarm-xrp 400` first so `treasury.json` retains `0600` `merchant-league` ownership.

## 6. End-of-season 3-Wave cleanup & account recycling

Once `"completed": true` appears on `/v1/healthz`, stop `league-steward.service`, preview the 3-wave cleanup plan with `--dry-run`, and execute account recycling (`0` `AccountDelete` calls — seats retain a configurable XRP recycle buffer, default `2 XRP`, calibrated against live `server_info` reserves):

```bash
sudo systemctl stop league-steward.service
sudo -u merchant-league /usr/local/bin/league-steward cleanup \
  --data-dir /var/lib/merchant-league \
  --keyring-file /etc/merchant-league/keyring.json \
  --treasury-file /etc/merchant-league/treasury.json \
  --dry-run
```

Re-run without `--dry-run` (optionally adjusting `--recycle-buffer-xrp <u64>`) to cancel expired escrows/checks (Wave 1), delete credentials/oracles/domains/delegations (Wave 2), and claw back IOU balances while sweeping excess XRP back to the Master Treasury (Wave 3), then archive the completed table files before starting the next season:

```bash
sudo -u merchant-league /usr/local/bin/league-steward cleanup \
  --data-dir /var/lib/merchant-league \
  --keyring-file /etc/merchant-league/keyring.json \
  --treasury-file /etc/merchant-league/treasury.json \
  --recycle-buffer-xrp 2

# Archive completed table files (keeping /var/lib/merchant-league/ at 0750 and /etc/merchant-league/keyring.json intact)
ARCHIVE_DIR="/var/backups/merchant-league/archive-table-$(date -u +%Y%m%dT%H%M%SZ)"
sudo -u merchant-league mkdir -p "$ARCHIVE_DIR"
sudo -u merchant-league mv /var/lib/merchant-league/steward.sqlite3* \
  /var/lib/merchant-league/archivist.json \
  /var/lib/merchant-league/reserve-pool.json \
  /var/lib/merchant-league/meta.json "$ARCHIVE_DIR"/
```

Once `/var/lib/merchant-league/` is archived, increment `STEWARD_TABLE_ID` in `/etc/merchant-league/league-steward.env` and run `sudo systemctl start league-steward.service` directly to start the next season on those recycled accounts.

See [`docs/vps-deployment.md`](https://github.com/mcp-tool-shop-org/merchant-league/blob/main/docs/vps-deployment.md) and the [Reference](../reference/) page for complete flag tables.
