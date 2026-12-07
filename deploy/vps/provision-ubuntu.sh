#!/usr/bin/env bash
# Idempotent Ubuntu 24.04 / Debian 12 VPS provisioning script for Merchant League `league-steward`
# behind Caddy 2 Auto-TLS.
#
# Run as root (e.g. `sudo bash deploy/vps/provision-ubuntu.sh`).
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
  echo "[provision] ERROR: run as root (sudo bash deploy/vps/provision-ubuntu.sh)" >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

echo "[provision] Installing base packages (sqlite3, ufw, systemd-timesyncd, apt HTTPS tools)..."
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq \
  ca-certificates \
  curl \
  debian-archive-keyring \
  debian-keyring \
  apt-transport-https \
  gnupg \
  sqlite3 \
  systemd-timesyncd \
  ufw

echo "[provision] Ensuring system user/group merchant-league and directory permissions..."
if ! getent group merchant-league >/dev/null 2>&1; then
  groupadd --system merchant-league
fi
if ! id -u merchant-league >/dev/null 2>&1; then
  useradd \
    --system \
    --gid merchant-league \
    --home-dir /var/lib/merchant-league \
    --no-create-home \
    --shell /usr/sbin/nologin \
    merchant-league
fi

install -d -m 0750 -o merchant-league -g merchant-league /var/lib/merchant-league
install -d -m 0750 -o merchant-league -g merchant-league /var/backups/merchant-league
install -d -m 0700 -o merchant-league -g merchant-league /etc/merchant-league

echo "[provision] Enabling NTP clock synchronization (required for Ed25519 60s read-auth skew window)..."
systemctl enable --now systemd-timesyncd
timedatectl set-ntp true || true

if ! command -v caddy >/dev/null 2>&1; then
  echo "[provision] Installing Caddy 2 from official Cloudsmith Debian repository..."
  EXPECTED_CADDY_FPR="$(printf '%s' "${CADDY_EXPECTED_PGP_FPR:-65760C51EDEA2017CEA2CA15155B6D79CA56EA34}" | tr '[:lower:]' '[:upper:]')"
  if ! [[ "$EXPECTED_CADDY_FPR" =~ ^[0-9A-F]{40}$ ]]; then
    echo "[provision] ERROR: CADDY_EXPECTED_PGP_FPR='$EXPECTED_CADDY_FPR' must be a 40-hex PGP fingerprint (default: 65760C51EDEA2017CEA2CA15155B6D79CA56EA34)" >&2
    exit 1
  fi
  TMP_CADDY_DIR="$(mktemp -d)"
  trap 'rm -rf -- "$TMP_CADDY_DIR"' EXIT
  install -d -m 0700 "$TMP_CADDY_DIR/gnupg"
  CADDY_KEY_ASC="$TMP_CADDY_DIR/caddy.gpg.key"
  CADDY_KEY_GPG="$TMP_CADDY_DIR/caddy.gpg"
  curl -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/gpg.key' -o "$CADDY_KEY_ASC"
  CADDY_KEY_META="$(GNUPGHOME="$TMP_CADDY_DIR/gnupg" gpg --batch --show-keys --with-colons "$CADDY_KEY_ASC")"
  if ! printf '%s\n' "$CADDY_KEY_META" | grep -q '^pub:' \
    || ! printf '%s\n' "$CADDY_KEY_META" | grep -q '^fpr:'; then
    echo "[provision] ERROR: downloaded Caddy archive key is not a valid PGP public key" >&2
    exit 1
  fi
  OBSERVED_CADDY_FPRS="$(printf '%s\n' "$CADDY_KEY_META" | awk -F: '/^fpr:/ { print toupper($10) }' | paste -sd, -)"
  if ! printf '%s\n' "$CADDY_KEY_META" | awk -F: '/^fpr:/ { print toupper($10) }' | grep -Fxq "$EXPECTED_CADDY_FPR"; then
    echo "[provision] ERROR: downloaded Caddy PGP key fingerprint(s) [${OBSERVED_CADDY_FPRS}] do not match expected $EXPECTED_CADDY_FPR (if Caddy rotated its signing key, verify the new fingerprint and pass CADDY_EXPECTED_PGP_FPR=<40-hex>)" >&2
    exit 1
  fi
  echo "[provision] Verified Caddy PGP public key fingerprint: $EXPECTED_CADDY_FPR"
  GNUPGHOME="$TMP_CADDY_DIR/gnupg" gpg --batch --yes --dearmor -o "$CADDY_KEY_GPG" "$CADDY_KEY_ASC"
  install -m 0644 -o root -g root "$CADDY_KEY_GPG" /usr/share/keyrings/caddy-stable-archive-keyring.gpg
  rm -rf -- "$TMP_CADDY_DIR"
  trap - EXIT
  curl -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/debian.deb.txt' \
    > /etc/apt/sources.list.d/caddy-stable.list
  chmod 0644 /usr/share/keyrings/caddy-stable-archive-keyring.gpg /etc/apt/sources.list.d/caddy-stable.list
  apt-get update -qq
  apt-get install -y -qq caddy
  systemctl stop caddy.service || true
fi

install -d -m 0750 -o caddy -g caddy /var/log/caddy

echo "[provision] Installing environment template, WAL backup script, systemd units, and Caddyfile..."
if [ ! -f /etc/merchant-league/league-steward.env ]; then
  install -m 0600 -o merchant-league -g merchant-league \
    "$SCRIPT_DIR/league-steward.env.example" /etc/merchant-league/league-steward.env
fi

install -m 0750 -o root -g merchant-league \
  "$SCRIPT_DIR/backup-wal.sh" /usr/local/bin/merchant-league-backup-wal.sh

install -m 0644 -o root -g root \
  "$SCRIPT_DIR/league-steward.service" /etc/systemd/system/league-steward.service
install -m 0644 -o root -g root \
  "$SCRIPT_DIR/league-steward-backup.service" /etc/systemd/system/league-steward-backup.service
install -m 0644 -o root -g root \
  "$SCRIPT_DIR/league-steward-backup.timer" /etc/systemd/system/league-steward-backup.timer

install -m 0644 -o root -g root \
  "$SCRIPT_DIR/Caddyfile" /etc/caddy/Caddyfile

# Provide a dedicated Caddy environment drop-in holding ONLY STEWARD_DOMAIN and STEWARD_PORT
# (never exposing /etc/merchant-league/ XRPL seeds to the caddy system user).
install -d -m 0755 /etc/caddy/env
if [ ! -f /etc/caddy/env/merchant-league.env ]; then
  cat > /etc/caddy/env/merchant-league.env <<'EOF'
STEWARD_DOMAIN=table.example.invalid
STEWARD_PORT=8470
EOF
  chown root:caddy /etc/caddy/env/merchant-league.env
  chmod 0640 /etc/caddy/env/merchant-league.env
fi

install -d -m 0755 /etc/systemd/system/caddy.service.d
cat > /etc/systemd/system/caddy.service.d/merchant-league.conf <<'EOF'
[Service]
EnvironmentFile=/etc/caddy/env/merchant-league.env
EOF

read_env_var() {
  local env_file="$1"
  local var_name="$2"
  (
    set -a
    # shellcheck disable=SC1090
    if ! source "$env_file"; then
      echo "[provision] ERROR: failed to source $env_file while reading $var_name (fix syntax errors and re-run: sudo bash deploy/vps/provision-ubuntu.sh)" >&2
      exit 1
    fi
    printf '%s' "${!var_name:-}"
  )
}

CADDY_PORT=""
if [ -f /etc/caddy/env/merchant-league.env ]; then
  if ! CADDY_PORT="$(read_env_var /etc/caddy/env/merchant-league.env STEWARD_PORT)"; then
    echo "[provision] ERROR: could not read STEWARD_PORT from /etc/caddy/env/merchant-league.env; fix the file and re-run: sudo bash deploy/vps/provision-ubuntu.sh" >&2
    exit 1
  fi
fi

STEWARD_ENV_PORT=""
if [ -f /etc/merchant-league/league-steward.env ]; then
  if ! STEWARD_ENV_PORT="$(read_env_var /etc/merchant-league/league-steward.env STEWARD_PORT)"; then
    echo "[provision] ERROR: could not read STEWARD_PORT from /etc/merchant-league/league-steward.env; fix the file and re-run: sudo bash deploy/vps/provision-ubuntu.sh" >&2
    exit 1
  fi
fi

if [ -n "$CADDY_PORT" ] && [ -n "$STEWARD_ENV_PORT" ] && [ "$CADDY_PORT" != "$STEWARD_ENV_PORT" ]; then
  echo "[provision] ERROR: STEWARD_PORT mismatch between /etc/caddy/env/merchant-league.env ($CADDY_PORT) and /etc/merchant-league/league-steward.env ($STEWARD_ENV_PORT); align STEWARD_PORT in both files and re-run: sudo bash deploy/vps/provision-ubuntu.sh" >&2
  exit 1
fi

PORT_SOURCE="default fallback"
if [ -n "$CADDY_PORT" ]; then
  EFFECTIVE_STEWARD_PORT="$CADDY_PORT"
  PORT_SOURCE="/etc/caddy/env/merchant-league.env"
elif [ -n "$STEWARD_ENV_PORT" ]; then
  EFFECTIVE_STEWARD_PORT="$STEWARD_ENV_PORT"
  PORT_SOURCE="/etc/merchant-league/league-steward.env"
else
  EFFECTIVE_STEWARD_PORT="8470"
fi
if ! [[ "$EFFECTIVE_STEWARD_PORT" =~ ^[0-9]+$ ]] || [ "${#EFFECTIVE_STEWARD_PORT}" -gt 5 ] || [ "$EFFECTIVE_STEWARD_PORT" -lt 1 ] || [ "$EFFECTIVE_STEWARD_PORT" -gt 65535 ]; then
  echo "[provision] ERROR: STEWARD_PORT in $PORT_SOURCE must be a numeric port in 1..65535, got '$EFFECTIVE_STEWARD_PORT'; fix STEWARD_PORT and re-run: sudo bash deploy/vps/provision-ubuntu.sh" >&2
  exit 1
fi

echo "[provision] Configuring UFW firewall (allow ONLY 22/tcp, 80/tcp, 443/tcp; deny public ${EFFECTIVE_STEWARD_PORT})..."
ufw default deny incoming
ufw default allow outgoing
ufw allow 22/tcp comment 'SSH'
ufw allow 80/tcp comment 'Caddy ACME HTTP-01 + HTTPS redirect'
ufw allow 443/tcp comment 'Caddy Auto-TLS HTTPS'
ufw deny "${EFFECTIVE_STEWARD_PORT}/tcp" comment 'Deny public access to loopback league-steward port'
ufw --force enable

systemctl daemon-reload
systemctl enable league-steward-backup.timer

echo "[provision] Validating /etc/caddy/Caddyfile..."
set -a
# shellcheck disable=SC1091
if ! source /etc/caddy/env/merchant-league.env; then
  echo "[provision] ERROR: failed to source /etc/caddy/env/merchant-league.env; fix syntax errors and re-run: sudo bash deploy/vps/provision-ubuntu.sh" >&2
  exit 1
fi
set +a
if ! caddy validate --config /etc/caddy/Caddyfile; then
  echo "[provision] ERROR: 'caddy validate --config /etc/caddy/Caddyfile' failed; verify STEWARD_DOMAIN and STEWARD_PORT in /etc/caddy/env/merchant-league.env and re-run: sudo bash deploy/vps/provision-ubuntu.sh" >&2
  exit 1
fi

if [ -z "${STEWARD_DOMAIN:-}" ] || [ "${STEWARD_DOMAIN}" = "table.example.invalid" ]; then
  echo "[provision] WARNING: STEWARD_DOMAIN is still placeholder '${STEWARD_DOMAIN:-unset}' in /etc/caddy/env/merchant-league.env; skipping systemctl enable --now caddy.service to prevent ACME failures." >&2
elif systemctl is-active --quiet caddy.service; then
  echo "[provision] Reloading active caddy.service for ${STEWARD_DOMAIN}..."
  systemctl reload caddy.service
else
  echo "[provision] Enabling and starting caddy.service for ${STEWARD_DOMAIN}..."
  systemctl enable --now caddy.service
fi

echo "[provision] OK: host provisioned."
echo "Next steps:"
echo "  1. Set your real STEWARD_DOMAIN in /etc/caddy/env/merchant-league.env (Caddy reads it there; league-steward does not use STEWARD_DOMAIN) and configure table settings in /etc/merchant-league/league-steward.env, then re-run: sudo bash deploy/vps/provision-ubuntu.sh"
echo "  2. Install /usr/local/bin/league-steward (0755)."
echo "  3. Run preflight, one-time Section 6 bootstrap, and start services per docs/vps-deployment.md."
