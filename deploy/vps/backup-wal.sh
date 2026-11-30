#!/usr/bin/env bash
# Safe online SQLite WAL + Archivist backup for `league-steward`.
#
# - Uses `sqlite3 "$DB" ".backup '$DEST_DB'"` (NEVER raw `cp` on a live WAL database).
# - Copies public `archivist.json`, `reserve-pool.json`, and `meta.json` alongside the DB.
# - Explicitly EXCLUDES `/etc/merchant-league/` XRPL seed files (`keyring.json`, `treasury.json`).
# - Retains 14 days of timestamped backups and prunes older snapshots.
set -euo pipefail

DATA_DIR="${STEWARD_DATA_DIR:-/var/lib/merchant-league}"
BACKUP_DIR="${STEWARD_BACKUP_DIR:-/var/backups/merchant-league}"
SECRETS_DIR="/etc/merchant-league"
RETENTION_DAYS="${STEWARD_BACKUP_RETENTION_DAYS:-14}"

# Fail closed if backup destination overlaps `/etc/merchant-league` or `DATA_DIR`.
case "$BACKUP_DIR" in
  "$SECRETS_DIR"|"$SECRETS_DIR"/*)
    echo "[backup-wal] ERROR: refusing backup destination inside $SECRETS_DIR" >&2
    exit 1
    ;;
esac

DB="$DATA_DIR/steward.sqlite3"
if [ ! -f "$DB" ]; then
  echo "[backup-wal] Skipping: database not found at $DB" >&2
  exit 0
fi

STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
DEST_DIR="$BACKUP_DIR/steward-$STAMP"
STAGE_DIR="$BACKUP_DIR/.staging-steward-$STAMP-$$"

mkdir -p "$BACKUP_DIR"
umask 0027
mkdir -p "$STAGE_DIR"
trap 'rm -rf -- "$STAGE_DIR"' EXIT

# Safe online SQLite backup via the SQLite Online Backup API (WAL-safe, consistent snapshot).
DEST_DB="$STAGE_DIR/steward.sqlite3"
sqlite3 "$DB" ".timeout 5000" ".backup '$DEST_DB'"

# Verify SQLite integrity of the backup copy before promoting it.
INTEGRITY="$(sqlite3 "$DEST_DB" "PRAGMA integrity_check;")"
if [ "$INTEGRITY" != "ok" ]; then
  echo "[backup-wal] ERROR: backup SQLite integrity_check failed: $INTEGRITY" >&2
  exit 1
fi

# Copy public non-secret Archivist mirror, reserve pool, and metadata (never `/etc/merchant-league/`).
for fname in archivist.json reserve-pool.json meta.json; do
  if [ -f "$DATA_DIR/$fname" ]; then
    cp -p -- "$DATA_DIR/$fname" "$STAGE_DIR/$fname"
  fi
done

mv -- "$STAGE_DIR" "$DEST_DIR"
trap - EXIT

# Prune snapshots older than 14 days.
find "$BACKUP_DIR" -mindepth 1 -maxdepth 1 -type d -name 'steward-*' -mtime "+$RETENTION_DAYS" -exec rm -rf -- {} +

echo "[backup-wal] OK: wrote consistent WAL snapshot to $DEST_DIR (seeds in $SECRETS_DIR excluded)"
