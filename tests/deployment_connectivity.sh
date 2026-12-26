#!/usr/bin/env bash
# Deployment connectivity gate (ADDITIONAL_TESTS A6).
#
# Proves the shipped deployment keeps the gateway OFF the public interface and
# that the Cloudflare tunnel target matches the container port:
#   * docker-compose.yml publishes the gateway on 127.0.0.1 only,
#   * the Dockerfile exposes/health-checks the same port (8134),
#   * every cloudflared FORWARD rule targets exactly http://localhost:8134 (the
#     address the container is published on) for BOTH expected public
#     hostnames, exposes EVERY path of its hostname (no `path:` restriction); no
#     rule uses a wildcard/all-interfaces origin, a catch-all forward (no
#     hostname), or a wildcard hostname, and each hostname's ^/metrics$ deny
#     (http_status:403/404) precedes its forward rule,
#   * a real container built from the Dockerfile is reachable at that EXACT
#     host address and REFUSED on the host's non-loopback address,
#   * `docker compose config` accepts the compose file.
#
# The ingress rules are validated by tests/cloudflared_ingress_gate.py, which
# FAILS on any YAML construct it does not model (`>-` block scalars, flow
# mappings, anchors, ...) and on any rule outside the exact shape (an extra
# `tcp://`/`HTTP://` service, a hostname-wide status rule that shadows a
# forward, a missing or misplaced terminal catch-all): a rule it cannot model
# can never silently pass.
#
# The container half binds the deployment's OWN origin address (127.0.0.1:8134),
# so run it on an isolated host: on the deployment host it either collides with
# the running gateway or, if the gateway is down, answers tunnel traffic that
# was meant for it. Against a live deployment, run the static half plus
# tests/deployment_external_probe.sh instead.
#
# Expected hostnames: with GATEWAY_HOST and GATEWAY_MAIL_DOMAIN unset this
# validates the repo TEMPLATE against its shipped placeholders. Set BOTH to
# validate a substituted copy (e.g. an operator's ~/.cloudflared/config.yml).
#
# The public (HTTPS) side of item 15 — both Cloudflare hostnames and the /metrics
# deny at the edge — is the operator-run tests/deployment_external_probe.sh,
# which needs the real DNS/tunnel.
#
# Env: COMPOSE_FILE, CLOUDFLARED_CONFIG, GATEWAY_HOST, GATEWAY_MAIL_DOMAIN.
# Set A6_SKIP_IMAGE_BUILD=1 to run only the static checks (fast, no network).
set -euo pipefail

read -r -a DOCKER <<< "${DOCKER:-docker}"
A6_SKIP_IMAGE_BUILD="${A6_SKIP_IMAGE_BUILD:-0}"
COMPOSE_FILE="${COMPOSE_FILE:-docker-compose.yml}"
CLOUDFLARED_CONFIG="${CLOUDFLARED_CONFIG:-cloudflared/config.yml}"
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
[[ -z "${non_loopback}" ]] || fail "compose must publish container port 8134 ONLY as 127.0.0.1:8134:8134, saw: ${non_loopback}"

log "static: Dockerfile exposes and health-checks 8134"
grep -q '^EXPOSE 8134$' Dockerfile || fail "Dockerfile must EXPOSE 8134"
grep -q 'localhost:8134/health/ready' Dockerfile || fail "Dockerfile healthcheck must use :8134/health/ready"

log "static: cloudflared forwards both hostnames to exactly http://localhost:8134 and denies /metrics"
[[ -f "${CLOUDFLARED_CONFIG}" ]] || fail "missing ${CLOUDFLARED_CONFIG}"
if [[ -n "${GATEWAY_HOST:-}" || -n "${GATEWAY_MAIL_DOMAIN:-}" ]]; then
  [[ -n "${GATEWAY_HOST:-}" && -n "${GATEWAY_MAIL_DOMAIN:-}" ]] \
    || fail "set BOTH GATEWAY_HOST and GATEWAY_MAIL_DOMAIN to validate a substituted cloudflared config"
  expect_hosts=(--expect-host "${GATEWAY_HOST}" --expect-host "autodiscover.${GATEWAY_MAIL_DOMAIN}")
else
  expect_hosts=()
fi
python3 tests/cloudflared_ingress_gate.py ${expect_hosts[@]+"${expect_hosts[@]}"} "${CLOUDFLARED_CONFIG}" \
  || fail "${CLOUDFLARED_CONFIG} must forward exactly the expected public hostnames to http://localhost:8134 with no path restriction and deny ^/metrics$ first (tests/cloudflared_ingress_gate.py)"


for doc in docs/CLOUDFLARED_SETUP.md docs/DEPLOY_RUNBOOK.md; do
  grep -q 'http://localhost:8134' "${doc}" || fail "${doc} must document http://localhost:8134"
done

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

# The tunnel connects to `http://localhost:<port>`. Bind that EXACT address so
# the gate proves the published mapping is reachable where cloudflared dials it,
# not merely on some arbitrary loopback port. The port is the one the validator
# above already proved (`exact_origin` accepts only `http://localhost:8134`), so
# it is reused here instead of being re-parsed from the file: a second, stricter
# reader would reject spellings the validator normalises (`http://LOCALHOST:8134`).
TUNNEL_PORT=8134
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
  if [[ "${attempt}" -lt 3 ]]; then
    log "docker build failed (attempt ${attempt}/3); retrying in $((attempt * 15))s"
    sleep $((attempt * 15))
  fi
done
[[ "${build_ok}" == "1" ]] || fail "docker build failed after 3 attempts"

log "running container with the EXACT compose/tunnel mapping 127.0.0.1:${TUNNEL_PORT}:8134"
"${DOCKER[@]}" rm -f "${CONTAINER}" >/dev/null 2>&1 || true
"${DOCKER[@]}" run -d --name "${CONTAINER}" \
  -p "127.0.0.1:${TUNNEL_PORT}:8134" \
  -e GATEWAY_BIND=0.0.0.0:8134 \
  -e GATEWAY_MAIL_DOMAIN=example.com \
  -e GATEWAY_HOST=calendar.example.com \
  -e GATEWAY_DATABASE_PATH=/var/lib/exchange-gateway/gateway.db \
  -e "GATEWAY_HMAC_SECRET=$(python3 -c 'import secrets; print(secrets.token_hex(32))')" \
  -e GATEWAY_JMAP_BASE=http://127.0.0.1:1/jmap \
  "${IMAGE_TAG}" >/dev/null \
  || fail "docker run failed to bind 127.0.0.1:${TUNNEL_PORT} (is the tunnel port already in use?)"

# `--noproxy '*'` on every probe of OUR OWN listener: with `http_proxy` set in
# the environment curl would send the request to the proxy, whose answer (e.g.
# a 403) would be mistaken for the container's.
for _ in $(seq 1 60); do
  if curl --noproxy '*' -fsS -o /dev/null --max-time 2 "http://localhost:${TUNNEL_PORT}/health/live"; then break; fi
  sleep 1
done
# Positive check at the EXACT host address cloudflared dials.
curl --noproxy '*' -fsS -o /dev/null --max-time 2 "http://localhost:${TUNNEL_PORT}/health/live" \
  || { "${DOCKER[@]}" logs "${CONTAINER}" >&2 || true; fail "container not live at http://localhost:${TUNNEL_PORT}"; }
log "container is live at the tunnel address http://localhost:${TUNNEL_PORT}"

log "assert the container's published host IP is 127.0.0.1"
# The single quotes are deliberate: `{{...}}` is docker's Go template, not shell.
# shellcheck disable=SC2016
HOST_IP="$("${DOCKER[@]}" inspect "${CONTAINER}" \
  --format '{{range $p, $conf := .HostConfig.PortBindings}}{{range $conf}}{{.HostIp}}{{end}}{{end}}')"
[[ "${HOST_IP}" == "127.0.0.1" ]] || fail "container published on ${HOST_IP:-<unset>}, expected 127.0.0.1"

EXT_IP="$(hostname -I 2>/dev/null | awk '{print $1}')"
if [[ -n "${EXT_IP}" && "${EXT_IP}" != "127.0.0.1" ]]; then
  log "assert the container is NOT reachable on ${EXT_IP}:${TUNNEL_PORT}"
  # Negative check: prove the gateway is NOT served on the public interface.
  # Clear-text HTTP is intentional here - it is a probe of our own container.
  probe_url="http://${EXT_IP}:${TUNNEL_PORT}/health/live" # NOSONAR intentional clear-text probe
  # 000 = the connection was refused (not published here). ANY HTTP status
  # means the port IS reachable on the public interface, even a 4xx/5xx, so
  # `curl -f` (which treats 4xx/5xx as failure) would miss the exposure.
  # `--noproxy '*'`: the check must measure THIS host's listener, never an HTTP
  # proxy's answer for the address (a proxy 403 would look like an exposure).
  probe_code="$(curl --noproxy '*' -sS -o /dev/null -w '%{http_code}' --max-time 2 "${probe_url}" 2>/dev/null || true)" # NOSONAR intentional clear-text probe
  if [[ "${probe_code}" != "000" ]]; then
    # Names the endpoint as host:port on purpose: reusing ${probe_url} here is a
    # second clear-text sink for the scanner (the probe itself is line 196).
    fail "gateway is reachable on the public interface ${EXT_IP}:${TUNNEL_PORT} (status ${probe_code})" # NOSONAR intentional clear-text probe
  fi
  log "public interface refused the connection (expected)"
else
  log "no non-loopback IPv4 found; skipping the public-interface refusal check"
fi

echo "deployment connectivity gate passed"
