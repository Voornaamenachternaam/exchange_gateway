#!/usr/bin/env bash
# Boot an isolated, DIGEST-PINNED Stalwart v1.1.0 for the live contract suite
# (ADDITIONAL_TESTS A2). Runs on a GitHub Actions runner; nothing here touches
# an operator's real deployment.
#
# What it does:
#   1. starts the pinned image in RECOVERY mode (management API on plain HTTP),
#   2. provisions a domain + TWO user accounts (the second one proves
#      cross-account permission isolation) with password credentials through
#      the JMAP management API (tests/stalwart/provision.py),
#   3. recreates the container WITHOUT recovery mode so the normal listeners
#      (including the plain-HTTP :8080 JMAP listener) start,
#   4. waits until both provisioned accounts can authenticate over JMAP.
#
# It writes `$STALWART_WORKDIR/stalwart.env` with the STALWART_JMAP_* variables
# the live tests read (plus `STALWART_JMAP_USER2`/`_PASS2` and the
# `STALWART_RESTART_MARKER` path the restart-durability phases share), and
# prints that path on stdout. Run it as a subprocess, then source the env file:
#
#   ENV_FILE="$(STALWART_KEEP=1 bash tests/stalwart/bootstrap.sh)"
#   . "$ENV_FILE"
#   cargo test --locked --test stalwart_live_contract -- --nocapture
#
# The assignment MUST sit INSIDE the command substitution: prefixing the
# `ENV_FILE=` assignment does not export STALWART_KEEP to the substituted
# command, so bootstrap would take its default of 0 and remove the container
# before the test command runs.
#
# With STALWART_KEEP=0 (the default) the container is removed when the script
# exits, so a caller that wants to run tests afterward must set STALWART_KEEP=1.
#
# Requirements: docker, curl, python3 with `argon2-cffi` (pip install argon2-cffi).
# Set STALWART_KEEP=1 to keep the container and data dir for debugging.
set -euo pipefail

read -r -a DOCKER <<< "${DOCKER:-docker}"
STALWART_IMAGE="${STALWART_IMAGE:-stalwartlabs/stalwart:v1.1.0@sha256:f772aa6ef8cd8018969fa491640f1436b0270eb14e2c219b5f37f1a77020837e}"
STALWART_CONTAINER="${STALWART_CONTAINER:-stalwart-live}"
STALWART_HTTP_PORT="${STALWART_HTTP_PORT:-8080}"
STALWART_DOMAIN="${STALWART_DOMAIN:-example.com}"
STALWART_HOSTNAME="${STALWART_HOSTNAME:-mail.example.com}"
STALWART_USER="${STALWART_USER:-user}"
# A SECOND account in the same domain: the live suite uses it to prove
# cross-account permission isolation (A2), and its password is generated here.
STALWART_SECOND_USER="${STALWART_SECOND_USER:-other}"
STALWART_KEEP="${STALWART_KEEP:-0}"
# Distinguish a caller-owned workdir (never deleted) from one this script
# created (removed on teardown unless STALWART_KEEP=1), so a run never leaves
# scratch config/db/env data behind.
if [[ -n "${STALWART_WORKDIR:-}" ]]; then
  STALWART_WORKDIR_OWNED=0
else
  STALWART_WORKDIR="$(mktemp -d)"
  STALWART_WORKDIR_OWNED=1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BASE_URL="http://127.0.0.1:${STALWART_HTTP_PORT}/jmap"
ADMIN_PASS="$(python3 -c 'import secrets; print(secrets.token_hex(16))')"
USER_PASS="$(python3 -c 'import secrets; print(secrets.token_urlsafe(18))')"
SECOND_USER_PASS="$(python3 -c 'import secrets; print(secrets.token_urlsafe(18))')"

log() { printf '[stalwart-bootstrap] %s\n' "$*" >&2; }

teardown() {
  if [[ "${STALWART_KEEP}" == "1" ]]; then
    log "STALWART_KEEP=1: leaving container ${STALWART_CONTAINER} and ${STALWART_WORKDIR}"
    return
  fi
  "${DOCKER[@]}" rm -f "${STALWART_CONTAINER}" >/dev/null 2>&1 || true
  if [[ "${STALWART_WORKDIR_OWNED}" == "1" ]]; then
    rm -rf "${STALWART_WORKDIR}"
  fi
}

dump_logs() {
  log "container logs (tail):"
  "${DOCKER[@]}" logs "${STALWART_CONTAINER}" 2>&1 | tail -40 >&2 || true
}

wait_for_http() {
  local url="$1" label="$2" attempts="${3:-60}"
  for ((i = 0; i < attempts; i++)); do
    if curl -fsS -o /dev/null --max-time 2 "${url}"; then
      log "${label} is up"
      return 0
    fi
    sleep 1
  done
  log "timed out waiting for ${label} (${url})"
  dump_logs
  return 1
}

wait_for_jmap_auth() {
  local user="$1" password="$2" attempts="${3:-60}"
  for ((i = 0; i < attempts; i++)); do
    if curl -fsS -o /dev/null --max-time 3 -u "${user}:${password}" \
      "${BASE_URL}/session"; then
      log "provisioned account ${user} authenticates over JMAP"
      return 0
    fi
    sleep 1
  done
  log "timed out waiting for JMAP authentication of ${user}"
  dump_logs
  return 1
}

mkdir -p "${STALWART_WORKDIR}/etc" "${STALWART_WORKDIR}/data"
# The image runs as uid 2000 and must WRITE the mounted config/data dirs, so
# those two are world-writable (no chown is available on every runner).
# The WORKDIR itself stays PRIVATE: `stalwart.env` lives there and the workflow
# SOURCES it, so a world-writable parent would let any local account replace
# the directory entry and execute commands as the workflow account — the 0600
# on the file protects only its contents, not its name.
chmod 0700 "${STALWART_WORKDIR}"
chmod 0777 "${STALWART_WORKDIR}/etc" "${STALWART_WORKDIR}/data"
cp "${SCRIPT_DIR}/config.json" "${STALWART_WORKDIR}/etc/config.json"
chmod 0644 "${STALWART_WORKDIR}/etc/config.json"

"${DOCKER[@]}" rm -f "${STALWART_CONTAINER}" >/dev/null 2>&1 || true
trap teardown EXIT

log "pulling ${STALWART_IMAGE}"
"${DOCKER[@]}" pull -q "${STALWART_IMAGE}" >/dev/null

log "starting recovery-mode container"
"${DOCKER[@]}" run -d --name "${STALWART_CONTAINER}" \
  -p "127.0.0.1:${STALWART_HTTP_PORT}:8080" \
  -e STALWART_RECOVERY_MODE=1 \
  -e "STALWART_RECOVERY_ADMIN=admin:${ADMIN_PASS}" \
  -v "${STALWART_WORKDIR}/etc:/etc/stalwart" \
  -v "${STALWART_WORKDIR}/data:/var/lib/stalwart" \
  "${STALWART_IMAGE}" >/dev/null

wait_for_http "http://127.0.0.1:${STALWART_HTTP_PORT}/healthz/live" "recovery listener"

log "provisioning domain ${STALWART_DOMAIN} and accounts ${STALWART_USER}, ${STALWART_SECOND_USER}"
python3 "${SCRIPT_DIR}/provision.py" \
  --base "${BASE_URL}" \
  --admin-pass "${ADMIN_PASS}" \
  --domain "${STALWART_DOMAIN}" \
  --hostname "${STALWART_HOSTNAME}" \
  --user "${STALWART_USER}" \
  --user-pass "${USER_PASS}" \
  --second-user "${STALWART_SECOND_USER}" \
  --second-user-pass "${SECOND_USER_PASS}" >&2

log "restarting without recovery mode (normal listeners)"
"${DOCKER[@]}" rm -f "${STALWART_CONTAINER}" >/dev/null
"${DOCKER[@]}" run -d --name "${STALWART_CONTAINER}" \
  -p "127.0.0.1:${STALWART_HTTP_PORT}:8080" \
  -v "${STALWART_WORKDIR}/etc:/etc/stalwart" \
  -v "${STALWART_WORKDIR}/data:/var/lib/stalwart" \
  "${STALWART_IMAGE}" >/dev/null

wait_for_http "http://127.0.0.1:${STALWART_HTTP_PORT}/healthz/live" "normal listener"
wait_for_jmap_auth "${STALWART_USER}@${STALWART_DOMAIN}" "${USER_PASS}"
wait_for_jmap_auth "${STALWART_SECOND_USER}@${STALWART_DOMAIN}" "${SECOND_USER_PASS}"

cat > "${STALWART_WORKDIR}/stalwart.env" <<EOF
export STALWART_JMAP_URL="${BASE_URL}"
export STALWART_JMAP_USER="${STALWART_USER}@${STALWART_DOMAIN}"
export STALWART_JMAP_PASS="${USER_PASS}"
# Second account for the cross-account permission-isolation live test (A2).
export STALWART_JMAP_USER2="${STALWART_SECOND_USER}@${STALWART_DOMAIN}"
export STALWART_JMAP_PASS2="${SECOND_USER_PASS}"
# State file shared by the two-phase restart-durability live test: phase 1
# records a mailbox here, the workflow restarts the container, phase 2 asserts
# it survived.
export STALWART_RESTART_MARKER="${STALWART_WORKDIR}/restart-marker.json"
# Aliases read by tests/jmap_calendar_deploy.rs.
export STALWART_USER="${STALWART_USER}@${STALWART_DOMAIN}"
export STALWART_PASS="${USER_PASS}"
EOF
chmod 0600 "${STALWART_WORKDIR}/stalwart.env"
log "wrote ${STALWART_WORKDIR}/stalwart.env (STALWART_JMAP_URL=${BASE_URL})"

# Print the env file path only; never echo the password.
echo "${STALWART_WORKDIR}/stalwart.env"
