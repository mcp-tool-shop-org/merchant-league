#!/usr/bin/env bash
# Safe online SQLite WAL + Archivist backup for `league-steward`.
#
# - Uses `sqlite3 "$DB" ".backup '$DEST_DB'"` (NEVER raw `cp` on a live WAL database).
# - Copies public `archivist.json`, `reserve-pool.json`, and `meta.json` alongside the DB.
# - Explicitly EXCLUDES `/etc/merchant-league/` XRPL seed files (`keyring.json`, `treasury.json`).
# - Retains 14 days of timestamped backups by default, always preserving at least MIN_SNAPSHOTS
#   valid snapshots regardless of age and capping total snapshots at MAX_SNAPSHOTS.
set -euo pipefail

DATA_DIR="${STEWARD_DATA_DIR:-/var/lib/merchant-league}"
BACKUP_DIR="${STEWARD_BACKUP_DIR:-/var/backups/merchant-league}"
SECRETS_DIR="/etc/merchant-league"
RETENTION_DAYS="${STEWARD_BACKUP_RETENTION_DAYS:-14}"
MIN_SNAPSHOTS="${MIN_SNAPSHOTS:-${STEWARD_BACKUP_MIN_SNAPSHOTS:-5}}"
MAX_SNAPSHOTS="${MAX_SNAPSHOTS:-${STEWARD_BACKUP_MAX_SNAPSHOTS:-168}}"
REQUIRE_DB="${REQUIRE_DB:-${STEWARD_BACKUP_REQUIRE_DB:-0}}"

if ! [[ "$RETENTION_DAYS" =~ ^[0-9]+$ ]]; then
  echo "[backup-wal] ERROR: STEWARD_BACKUP_RETENTION_DAYS must be an unsigned integer, got '$RETENTION_DAYS'" >&2
  exit 1
fi
if ! [[ "$MIN_SNAPSHOTS" =~ ^[0-9]+$ ]]; then
  echo "[backup-wal] ERROR: MIN_SNAPSHOTS must be an unsigned integer, got '$MIN_SNAPSHOTS'" >&2
  exit 1
fi
if ! [[ "$MAX_SNAPSHOTS" =~ ^[0-9]+$ ]]; then
  echo "[backup-wal] ERROR: MAX_SNAPSHOTS must be an unsigned integer, got '$MAX_SNAPSHOTS'" >&2
  exit 1
fi
if [ "$REQUIRE_DB" != "0" ] && [ "$REQUIRE_DB" != "1" ]; then
  echo "[backup-wal] ERROR: REQUIRE_DB must be 0 or 1, got '$REQUIRE_DB'" >&2
  exit 1
fi

# Reject raw backup paths containing single quotes or control newlines before canonicalization
# (sqlite3 `.backup '$DEST_DB'` uses single quotes; trailing newlines would otherwise be stripped).
case "$BACKUP_DIR" in
  *"'"*|*$'\n'*|*$'\r'*)
    echo "[backup-wal] ERROR: refusing backup destination '$BACKUP_DIR' containing single quotes or newlines; set STEWARD_BACKUP_DIR=/var/backups/merchant-league" >&2
    exit 1
    ;;
esac

DATA_DIR="$(realpath -m -- "$DATA_DIR")"
BACKUP_DIR="$(realpath -m -- "$BACKUP_DIR")"
SECRETS_DIR="$(realpath -m -- "$SECRETS_DIR")"

# Fail closed if canonicalized backup destination contains single quotes/newlines,
# equals '/', or overlaps `/etc/merchant-league` or `DATA_DIR`.
case "$BACKUP_DIR" in
  *"'"*|*$'\n'*|*$'\r'*)
    echo "[backup-wal] ERROR: refusing canonicalized backup destination '$BACKUP_DIR' containing single quotes or newlines; set STEWARD_BACKUP_DIR=/var/backups/merchant-league" >&2
    exit 1
    ;;
  /)
    echo "[backup-wal] ERROR: refusing backup destination '$BACKUP_DIR' at filesystem root /; set STEWARD_BACKUP_DIR=/var/backups/merchant-league" >&2
    exit 1
    ;;
  "$SECRETS_DIR"|"$SECRETS_DIR"/*)
    echo "[backup-wal] ERROR: refusing backup destination '$BACKUP_DIR' inside $SECRETS_DIR; set STEWARD_BACKUP_DIR=/var/backups/merchant-league" >&2
    exit 1
    ;;
  "$DATA_DIR"|"$DATA_DIR"/*)
    echo "[backup-wal] ERROR: refusing backup destination '$BACKUP_DIR' inside $DATA_DIR; set STEWARD_BACKUP_DIR=/var/backups/merchant-league" >&2
    exit 1
    ;;
esac

DB="$DATA_DIR/steward.sqlite3"
if [ ! -f "$DB" ]; then
  if [ -f "$DATA_DIR/meta.json" ] || [ "$REQUIRE_DB" = "1" ]; then
    echo "[backup-wal] ERROR: missing steward.sqlite3 after bootstrap at $DB; verify STEWARD_DATA_DIR, check 'systemctl status league-steward.service' / 'journalctl -u league-steward', or restore a snapshot from $BACKUP_DIR per docs/vps-deployment.md Section 8" >&2
    exit 1
  fi
  echo "[backup-wal] PRE_BOOTSTRAP_NO_DB: skipping backup because database does not exist yet at $DB (run docs/vps-deployment.md Section 6 bootstrap to initialize it, or set REQUIRE_DB=1 to require an existing DB)" >&2
  exit 0
fi

STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
DEST_BASE="$BACKUP_DIR/steward-$STAMP"
DEST_DIR="$DEST_BASE"
STAGE_DIR="$BACKUP_DIR/.staging-steward-$STAMP-$$"

mkdir -p "$BACKUP_DIR"
umask 0027
mkdir -p "$STAGE_DIR"
trap 'rm -rf -- "$STAGE_DIR"' EXIT

# Copy public non-secret Archivist mirror, reserve pool, and metadata BEFORE running sqlite3 .backup
# so SQLite is always at least as recent as the copied JSON files (allowing daemon.rs:2070 prefix
# recovery if a turn advances mid-backup; never `/etc/merchant-league/`).
for fname in archivist.json reserve-pool.json meta.json; do
  if [ -f "$DATA_DIR/$fname" ]; then
    cp -p -- "$DATA_DIR/$fname" "$STAGE_DIR/$fname"
  fi
done

# Safe online SQLite backup via the SQLite Online Backup API (WAL-safe, consistent snapshot).
DEST_DB="$STAGE_DIR/steward.sqlite3"
sqlite3 "$DB" ".timeout 5000" ".backup '$DEST_DB'"

# Verify SQLite integrity of the backup copy before promoting it.
INTEGRITY="$(sqlite3 "$DEST_DB" "PRAGMA integrity_check;")"
if [ "$INTEGRITY" != "ok" ]; then
  echo "[backup-wal] ERROR: backup SQLite integrity_check failed for source $DB: $INTEGRITY (check free space via 'df -h \"$BACKUP_DIR\"', verify source DB health via 'sudo -u merchant-league sqlite3 \"$DB\" \"PRAGMA integrity_check;\"' and 'league-steward status --data-dir \"$DATA_DIR\"', or inspect recent snapshots in $BACKUP_DIR)" >&2
  exit 1
fi

if [ -e "$DEST_DIR" ]; then
  suffix=1
  while [ -e "${DEST_BASE}-${suffix}" ]; do
    suffix=$((suffix + 1))
  done
  DEST_DIR="${DEST_BASE}-${suffix}"
fi

mv -T -- "$STAGE_DIR" "$DEST_DIR"
trap - EXIT

# Collect all steward-* snapshots sorted newest-first by mtime (tie-broken by path descending).
mapfile -d '' -t ALL_SNAPSHOTS < <(
  find "$BACKUP_DIR" -mindepth 1 -maxdepth 1 -type d -name 'steward-*' -printf '%T@\t%p\0' \
    | sort -z -t $'\t' -k1,1nr -k2,2r \
    | while IFS= read -r -d '' entry; do
        printf '%s\0' "${entry#*$'\t'}"
      done
)

# Preserve at least the newest MIN_SNAPSHOTS valid snapshots regardless of age.
declare -A PRESERVE=()
valid_preserved=0
if [ "$MIN_SNAPSHOTS" -gt 0 ]; then
  for snap in "${ALL_SNAPSHOTS[@]}"; do
    [ -n "$snap" ] || continue
    if [ -f "$snap/steward.sqlite3" ] && [ "$(sqlite3 "$snap/steward.sqlite3" "PRAGMA integrity_check;" 2>/dev/null || true)" = "ok" ]; then
      PRESERVE["$snap"]=1
      valid_preserved=$((valid_preserved + 1))
      if [ "$valid_preserved" -ge "$MIN_SNAPSHOTS" ]; then
        break
      fi
    fi
  done
fi

# Skip snapshot pruning unless at least one valid snapshot is preserved (when MIN_SNAPSHOTS > 0).
if [ "$MIN_SNAPSHOTS" -eq 0 ] || [ "$valid_preserved" -ge 1 ]; then
  declare -A AGED_OUT=()
  while IFS= read -r -d '' old_snap; do
    [ -n "$old_snap" ] && AGED_OUT["$old_snap"]=1
  done < <(find "$BACKUP_DIR" -mindepth 1 -maxdepth 1 -type d -name 'steward-*' -mtime "+$RETENTION_DAYS" -print0)

  effective_max="$MAX_SNAPSHOTS"
  if [ "$effective_max" -gt 0 ] && [ "$effective_max" -lt "$MIN_SNAPSHOTS" ]; then
    effective_max="$MIN_SNAPSHOTS"
  fi

  kept_count="${#PRESERVE[@]}"
  for snap in "${ALL_SNAPSHOTS[@]}"; do
    [ -n "$snap" ] || continue
    if [ -n "${PRESERVE[$snap]:-}" ]; then
      continue
    fi
    if [ -n "${AGED_OUT[$snap]:-}" ]; then
      rm -rf -- "$snap"
    elif [ "$effective_max" -gt 0 ] && [ "$kept_count" -ge "$effective_max" ]; then
      rm -rf -- "$snap"
    else
      kept_count=$((kept_count + 1))
    fi
  done
fi

# Prune orphaned staging dirs older than 1 day.
find "$BACKUP_DIR" -mindepth 1 -maxdepth 1 -type d -name '.staging-steward-*' -mmin +1440 -exec rm -rf -- {} +

echo "[backup-wal] OK: wrote consistent WAL snapshot to $DEST_DIR (seeds in $SECRETS_DIR excluded)"
