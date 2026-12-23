#!/usr/bin/env bash
# Deployment connectivity gate (ADDITIONAL_TESTS A6).
#
# Proves the shipped deployment keeps the gateway OFF the public interface and
# that the Cloudflare tunnel target matches the container port:
#   * docker-compose.yml publishes the gateway on 127.0.0.1 only,
#   * the Dockerfile exposes/health-checks the same port (8134),
#   * the documented cloudflared ingress targets localhost:8134,
#   * a real container built from the Dockerfile is reachable on loopback and
#     REFUSED on the host's non-loopback address,
#   * `docker compose config` accepts the compose file.
#
# Set A6_SKIP_IMAGE_BUILD=1 to run only the static checks (fast, no network).
set -euo pipefail

read -r -a DOCKER <<< "${DOCKER:-docker}"
A6_SKIP_IMAGE_BUILD="${A6_SKIP_IMAGE_BUILD:-0}"
COMPOSE_FILE="${COMPOSE_FILE:-docker-compose.yml}"
IMAGE_TAG="${IMAGE_TAG:-exchange-gateway:connectivity-ci}"
CONTAINER="${CONTAINER:-exchange-gateway-connectivity}"

fail() { echo "::error::$*" >&2; exit 1; }
log() { echo "[deployment-connectivity] $*" >&2; }

[[ -f "${COMPOSE_FILE}" ]] || fail "missing ${COMPOSE_FILE}"
[[ -f Dockerfile ]] || fail "missing Dockerfile"

log "static: compose publishes 8134 on loopback only"
grep -Eq '^[[:space:]]*-[[:space:]]*"?127\.0\.0\.1:8134:8134"?[[:space:]]*$' "${COMPOSE_FILE}" \
  || fail "compose must publish exactly 127.0.0.1:8134:8134"
non_loopback="$(grep -E '^[[:space:]]*-[[:space:]]*"?([0-9.]+:)?8134:8134"?[[:space:]]*$' "${COMPOSE_FILE}" \
  | grep -v '127.0.0.1:8134:8134' || true)"
[[ -z "${non_loopback}" ]] || fail "compose publishes 8134 on a non-loopback interface: ${non_loopback}"

log "static: Dockerfile exposes and health-checks 8134"
grep -q '^EXPOSE 8134$' Dockerfile || fail "Dockerfile must EXPOSE 8134"
grep -q 'localhost:8134/health/ready' Dockerfile || fail "Dockerfile healthcheck must use :8134/health/ready"

log "static: cloudflared ingress targets localhost:8134"
grep -q 'localhost:8134' docs/CLOUDFLARED_SETUP.md || fail "docs/CLOUDFLARED_SETUP.md must target localhost:8134"

log "static: public ingress denies the unauthenticated /metrics surface"
[[ -f cloudflared/config.yml ]] || fail "missing cloudflared/config.yml"
python3 - <<'PY' || fail "every public cloudflared hostname must deny ^/metrics$ before its forward rule"
import re
import sys

hosts = []
denied = set()
for line in open("cloudflared/config.yml"):
    host = re.match(r"\s*-\s*hostname:\s*(\S+)", line)
    if host:
        hosts.append(host.group(1))
        continue
    if re.match(r"\s*path:\s*\^/metrics\$", line) and hosts:
        denied.add(hosts[-1])
missing = [h for h in hosts if h not in denied]
if missing:
    print(
        "::error::cloudflared hostname(s) forward /metrics publicly: "
        + ", ".join(sorted(set(missing))),
        file=sys.stderr,
    )
    sys.exit(1)
PY

log "validate compose file"
"${DOCKER[@]}" compose -f "${COMPOSE_FILE}" config -q || fail "docker compose config rejected ${COMPOSE_FILE}"

# Inspect the NORMALIZED port configuration: a second publication of container
# port 8134 on another interface (e.g. `0.0.0.0:18134:8134`) does not match the
# textual patterns above but WOULD expose the gateway publicly.
compose_json="$("${DOCKER[@]}" compose -f "${COMPOSE_FILE}" config --format json)" \
  || fail "docker compose config --format json failed"
printf '%s' "${compose_json}" | python3 -c '
import json, sys
cfg = json.load(sys.stdin)
published = 0
bad = []
for name, svc in (cfg.get("services") or {}).items():
    for port in svc.get("ports") or []:
        if int(port.get("target", 0)) != 8134:
            continue
        published += 1
        host_ip = (port.get("host_ip") or "").strip()
        if host_ip not in ("127.0.0.1", "::1"):
            # Kept quote-free so the program parses on Python < 3.12 (PEP 701
            # allows the same quote inside an f-string expression only from
            # 3.12); the runner image is not guaranteed to be that new.
            host_label = host_ip or "<all interfaces>"
            published_port = port.get("published")
            target_port = port.get("target")
            bad.append(
                f"{name}: host_ip={host_label} "
                f"published={published_port} target={target_port}"
            )
if bad:
    print("::error::container port 8134 is published on a non-loopback interface: "
          + "; ".join(bad), file=sys.stderr)
    sys.exit(1)
if published == 0:
    print("::error::no compose publication of container port 8134", file=sys.stderr)
    sys.exit(1)
' || fail "compose must publish container port 8134 on loopback only"

if [[ "${A6_SKIP_IMAGE_BUILD}" == "1" ]]; then
  log "A6_SKIP_IMAGE_BUILD=1: skipping image build/run checks"
  echo "deployment connectivity static checks passed"
  exit 0
fi

PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
cleanup() { "${DOCKER[@]}" rm -f "${CONTAINER}" >/dev/null 2>&1 || true; }
trap cleanup EXIT

log "building image ${IMAGE_TAG} from Dockerfile (this compiles the release binary)"
# Docker Hub anonymous pulls intermittently answer 401/429 (rate limiting on
# the shared runner IP). Retry the build a few times with backoff so a
# transient registry hiccup does not fail the connectivity gate.
build_ok=0
for attempt in 1 2 3; do
  if "${DOCKER[@]}" build -t "${IMAGE_TAG}" . >/dev/null; then
    build_ok=1
    break
  fi
  log "docker build failed (attempt ${attempt}/3); retrying in $((attempt * 15))s"
  sleep $((attempt * 15))
done
[[ "${build_ok}" == "1" ]] || fail "docker build failed after 3 attempts"

log "running container with the compose mapping 127.0.0.1:${PORT}:8134"
"${DOCKER[@]}" rm -f "${CONTAINER}" >/dev/null 2>&1 || true
"${DOCKER[@]}" run -d --name "${CONTAINER}" \
  -p "127.0.0.1:${PORT}:8134" \
  -e GATEWAY_BIND=0.0.0.0:8134 \
  -e GATEWAY_MAIL_DOMAIN=example.com \
  -e GATEWAY_HOST=calendar.example.com \
  -e GATEWAY_DATABASE_PATH=/var/lib/exchange-gateway/gateway.db \
  -e "GATEWAY_HMAC_SECRET=$(python3 -c 'import secrets; print(secrets.token_hex(32))')" \
  -e GATEWAY_JMAP_BASE=http://127.0.0.1:1/jmap \
  "${IMAGE_TAG}" >/dev/null

for _ in $(seq 1 60); do
  if curl -fsS -o /dev/null --max-time 2 "http://127.0.0.1:${PORT}/health/live"; then break; fi
  sleep 1
done
curl -fsS -o /dev/null --max-time 2 "http://127.0.0.1:${PORT}/health/live" \
  || { "${DOCKER[@]}" logs "${CONTAINER}" >&2 || true; fail "container not live on loopback"; }
log "container is live on loopback"

log "assert the container's published host IP is 127.0.0.1"
HOST_IP="$("${DOCKER[@]}" inspect "${CONTAINER}" \
  --format '{{range $p, $conf := .HostConfig.PortBindings}}{{range $conf}}{{.HostIp}}{{end}}{{end}}')"
[[ "${HOST_IP}" == "127.0.0.1" ]] || fail "container published on ${HOST_IP:-<unset>}, expected 127.0.0.1"

EXT_IP="$(hostname -I 2>/dev/null | awk '{print $1}')"
if [[ -n "${EXT_IP}" && "${EXT_IP}" != "127.0.0.1" ]]; then
  log "assert the container is NOT reachable on ${EXT_IP}:${PORT}"
  # Negative check: prove the gateway is NOT served on the public interface.
  # Clear-text HTTP is intentional here - it is a probe of our own container.
  probe_url="http://${EXT_IP}:${PORT}/health/live" # NOSONAR intentional clear-text probe
  if curl -fsS -o /dev/null --max-time 2 "${probe_url}"; then # NOSONAR intentional clear-text probe
    fail "gateway is reachable on the public interface ${EXT_IP}:${PORT}"
  fi
  log "public interface refused the connection (expected)"
else
  log "no non-loopback IPv4 found; skipping the public-interface refusal check"
fi

echo "deployment connectivity gate passed"
