#!/usr/bin/env bash
# Install the Horizon binary + systemd unit on a Linux server.
#
#   curl -fsSL https://raw.githubusercontent.com/interpretica-io/horizon/main/deploy/install.sh | sudo bash
#
# Environment overrides:
#   HORIZON_REPO     GitHub repo         (default: interpretica-io/horizon)
#   HORIZON_VERSION  release tag or      (default: latest)
#   PREFIX           binary install dir  (default: /usr/local/bin)
#   ETC_DIR          config dir          (default: /etc/horizon)
set -euo pipefail

REPO="${HORIZON_REPO:-interpretica-io/horizon}"
VERSION="${HORIZON_VERSION:-latest}"
PREFIX="${PREFIX:-/usr/bin}"
ETC_DIR="${ETC_DIR:-/etc/horizon}"

if [ "$(id -u)" -ne 0 ]; then
  echo "error: run as root (sudo)." >&2
  exit 1
fi

case "$(uname -m)" in
  x86_64|amd64)  ARCH=x86_64 ;;
  aarch64|arm64) ARCH=aarch64 ;;
  *) echo "error: unsupported arch $(uname -m)" >&2; exit 1 ;;
esac
ASSET="horizon-${ARCH}-unknown-linux-musl"

if [ "$VERSION" = "latest" ]; then
  URL="https://github.com/${REPO}/releases/latest/download/${ASSET}"
else
  URL="https://github.com/${REPO}/releases/download/${VERSION}/${ASSET}"
fi

echo ">> downloading ${ASSET} (${VERSION})"
tmp="$(mktemp)"
curl -fsSL "$URL" -o "$tmp"
install -m 0755 "$tmp" "${PREFIX}/horizon"
rm -f "$tmp"
echo ">> installed ${PREFIX}/horizon"

# Service user (no login, no home).
if ! id horizon >/dev/null 2>&1; then
  useradd --system --no-create-home --shell /usr/sbin/nologin horizon
  echo ">> created user 'horizon'"
fi

mkdir -p "${ETC_DIR}/hooks.d" "${ETC_DIR}/secrets"
mkdir -p /var/lib/horizon/logs
chown -R horizon:horizon /var/lib/horizon
chmod 750 "${ETC_DIR}/secrets"

# Minimal config with a random API token; everything else (listen,
# database_url, logs_dir, hooks_dir) has a built-in default.
if [ ! -f "${ETC_DIR}/settings.json" ]; then
  token="$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')"
  cat > "${ETC_DIR}/settings.json" <<JSON
{
  "api_token": "${token}",
  "run_user": "horizon"
}
JSON
  chmod 640 "${ETC_DIR}/settings.json"
  echo ">> wrote ${ETC_DIR}/settings.json with a generated api_token"
fi
chown -R horizon:horizon "${ETC_DIR}"

# Provision the default local database (matching the built-in database_url)
# when a local PostgreSQL is reachable. Idempotent; skipped for remote Postgres.
if id postgres >/dev/null 2>&1 \
   && su -s /bin/sh postgres -c "psql -qAtc 'SELECT 1'" >/dev/null 2>&1; then
  if [ -z "$(su -s /bin/sh postgres -c "psql -qAtc \"SELECT 1 FROM pg_roles WHERE rolname='horizon'\"")" ]; then
    su -s /bin/sh postgres -c "psql -qc \"CREATE USER horizon PASSWORD 'horizon'\""
  fi
  if [ -z "$(su -s /bin/sh postgres -c "psql -qAtc \"SELECT 1 FROM pg_database WHERE datname='horizon'\"")" ]; then
    su -s /bin/sh postgres -c "psql -qc \"CREATE DATABASE horizon OWNER horizon\""
  fi
  echo ">> postgres database 'horizon' ready"
else
  echo ">> no local postgres; create the database yourself (see README)"
fi

echo ">> installing systemd unit"
curl -fsSL "https://raw.githubusercontent.com/${REPO}/main/deploy/horizon.service" \
  -o /etc/systemd/system/horizon.service
systemctl daemon-reload

cat <<EOF

Horizon installed. An API token was generated into ${ETC_DIR}/settings.json.
Next steps:
  1. drop hook fragments into ${ETC_DIR}/hooks.d/
     (or: horizon hooks add deploy --command "deploy.sh")
  2. systemctl enable --now horizon
For a non-local database, set "database_url" in ${ETC_DIR}/settings.json.
  5. horizon hooks ls --config ${ETC_DIR}/settings.json

Manage with:
  systemctl status horizon
  systemctl reload horizon          # reload hooks (SIGHUP)
  horizon runs ls --config ${ETC_DIR}/settings.json
EOF
