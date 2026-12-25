#!/usr/bin/env bash
# External HTTPS acceptance probe for ROADMAP item 15 (deployment connectivity).
#
# OPERATOR-RUN against the real Cloudflare deployment: it needs the public DNS
# records and the tunnel, so it cannot run on a CI runner. It complements
# tests/deployment_connectivity.sh, which proves the loopback side and the
# tunnel target locally.
#
# Proves, over public HTTPS with the default trust store:
#   * the canonical gateway host serves `/health/live`,
#   * the canonical host forwards the Exchange PROTOCOL paths, not only
#     `/health*` (an EAS `OPTIONS` answers 200, an unauthenticated EWS request
#     answers the gateway's 401 challenge; a route limited to the health path
#     answers 404 for both),
#   * the autodiscover host returns the gateway's Autodiscover document over
#     TLS, and - with GATEWAY_USER - advertises exactly the canonical
#     `https://$GATEWAY_HOST/...` endpoints,
#   * the unauthenticated `/metrics` surface is denied at the public ingress on
#     BOTH hostnames (ROADMAP item 21 / cloudflared `^/metrics$` rule),
#   * the bare root domain is NOT routed to the gateway, and an unlisted
#     subdomain does not reach it either (no wildcard host exposure). A
#     transport failure (TLS, timeout, refused connection) is FAILED, never
#     accepted as "not routed": only a completed HTTP exchange, or an absent
#     DNS record (which cannot route anywhere), proves a hostname is unrouted.
#
# This is a SAMPLING check, not a path inventory: it cannot see a route that
# forwards paths it never requests, so route absence for the whole host must be
# confirmed in the Cloudflare dashboard / active ingress as well (see
# docs/DEPLOY_RUNBOOK.md §3.1 and docs/CLOUDFLARED_SETUP.md Step 7).
#
# Required env:
#   GATEWAY_HOST          public EAS/EWS host, e.g. calendar.example.com
#   GATEWAY_MAIL_DOMAIN   root/mail domain,      e.g. example.com
# Optional:
#   GATEWAY_USER          if set, the Autodiscover POX body is asserted to
#                         advertise the canonical EWS/ActiveSync endpoints.
#
# Usage: deployment_external_probe.sh [--self-test]
# `--self-test` pins the transport-failure classification against a local HTTP
# server and a reserved `.invalid` name (CI runs it; it needs no deployment).
#
# Requires curl 8.4.0 or newer: the 1 MiB body bound uses `--max-filesize`, which
# only aborts an unknown-length transfer from 8.4.0 on (curl's max-filesize docs:
# "before curl 8.4.0, when the file size is not known prior to download, for such
# files this option has no effect"). An older curl is refused at startup rather
# than silently retaining an unbounded body.
set -euo pipefail

fail() { echo "::error::$*" >&2; exit 1; }
log() { echo "[external-probe] $*" >&2; }

FETCH_BODY=""
FETCH_STATUS="000"
ROUTE_VERDICT=""

# fetch URL [extra curl args...] -> curl's EXIT STATUS; sets FETCH_STATUS (the
# final HTTP status, 000 when no response was received) and FETCH_BODY. Callers
# MUST inspect the return status: an empty body with no status is a transport
# failure, not an answer from the deployment.
fetch() {
  local url="$1"
  shift
  local body_file rc=0
  body_file="$(mktemp "${TMPDIR:-/tmp}/deployment-probe.XXXXXX")" || return 99
  # `--max-filesize` bounds what this probe retains: a deployment that answers a
  # probe path with a huge body is a failure (curl exit 63), not a body to load.
  FETCH_STATUS="$(curl -sS -o "${body_file}" -w '%{http_code}' \
    --connect-timeout 10 --max-time 30 --max-filesize 1048576 "$@" "${url}" 2>/dev/null)" || rc=$?
  FETCH_BODY=""
  if [[ -s "${body_file}" ]]; then
    FETCH_BODY="$(cat "${body_file}")"
  fi
  rm -f "${body_file}"
  [[ -n "${FETCH_STATUS}" ]] || FETCH_STATUS="000"
  return "${rc}"
}

# require_curl -> refuses a curl older than 8.4.0, whose `--max-filesize` does not
# bound an unknown-length response (see the header). Major and minor are compared
# as integers: 8.10 is newer than 8.4.
require_curl() {
  local version major minor
  version="$(curl --version 2>/dev/null | sed -n '1s/^curl \([0-9][0-9.]*\).*/\1/p')"
  if [[ -z "${version}" ]]; then
    fail "cannot read the curl version; the probe needs curl >= 8.4.0 for its body bound"
  fi
  major="${version%%.*}"
  minor="${version#*.}"
  minor="${minor%%.*}"
  if ((major < 8 || (major == 8 && minor < 4))); then
    fail "curl ${version} is older than 8.4.0: --max-filesize does not bound an unknown-length response there, so the probe's 1 MiB body bound would not hold"
  fi
}

# route_verdict URL -> `exposed`, `clear`, `dns-absent` or `inconclusive:RC:STATUS`.
# Only a COMPLETED exchange whose body is not the gateway's, or an absent DNS
# record, proves the hostname is unrouted.
# route_verdict URL [extra curl args...] -> prints the verdict and sets
# ROUTE_VERDICT. Callers that need FETCH_STATUS too must call it directly (not in
# `$( )`): a command substitution runs in a subshell, so the status of the
# request would never reach them.
route_verdict() {
  local url="$1"
  shift
  local rc=0
  fetch "${url}" "$@" || rc=$?
  case "${rc}" in
    0)
      if [[ "${FETCH_BODY}" == "alive" ]]; then
        ROUTE_VERDICT="exposed"
      else
        ROUTE_VERDICT="clear"
      fi
      ;;
    6) ROUTE_VERDICT="dns-absent" ;;
    *) ROUTE_VERDICT="inconclusive:${rc}:${FETCH_STATUS}" ;;
  esac
  echo "${ROUTE_VERDICT}"
}

# check_not_routed LABEL URL -> fails unless the hostname provably does not
# reach the gateway.
check_not_routed() {
  local label="$1"
  local url="$2"
  local verdict detail
  # No command substitution: this call must leave FETCH_STATUS of THIS request in
  # place, or the diagnostic below reports another request's status.
  route_verdict "${url}" >/dev/null
  verdict="${ROUTE_VERDICT}"
  case "${verdict}" in
    clear)
      log "${label}: ${url} answered HTTP ${FETCH_STATUS} and did not serve the gateway"
      ;;
    dns-absent)
      log "${label}: ${url} does not resolve (no DNS record, so no route)"
      ;;
    exposed)
      fail "${label}: ${url} served the gateway liveness body; that route must not exist"
      ;;
    inconclusive:*)
      detail="${verdict#inconclusive:}"
      fail "${label}: ${url}: the exchange did not complete (curl exit ${detail%%:*}, HTTP ${detail##*:}); a TLS failure, timeout or refused connection does not prove the hostname is unrouted - fix the path and re-run"
      ;;
    *)
      fail "${label}: ${url}: unexpected probe verdict ${verdict}"
      ;;
  esac
}

# self_test pins the helper classification with NO deployment and NO public
# network: a local HTTP server serves the gateway's liveness body, a reserved
# `.invalid` name cannot resolve, and a closed port cannot connect. Mutation it
# catches: if `fetch` drops curl's exit status (the pre-fix `body_of` swallowed
# it with `|| true`), the closed port is classified `clear` instead of
# `inconclusive`, and an unroutable host would pass as "not routed".
SELF_TEST_DIR=""
SELF_TEST_PID=""
self_test_cleanup() {
  if [[ -n "${SELF_TEST_PID}" ]]; then
    kill "${SELF_TEST_PID}" 2>/dev/null || true
  fi
  if [[ -n "${SELF_TEST_DIR}" ]]; then
    rm -rf "${SELF_TEST_DIR}"
  fi
}

self_test() {
  local port_file port failures=0
  SELF_TEST_DIR="$(mktemp -d)" || { echo "FAIL: mktemp"; exit 1; }
  trap self_test_cleanup EXIT
  port_file="${SELF_TEST_DIR}/port"
  mkdir -p "${SELF_TEST_DIR}/www/health"
  printf 'alive' > "${SELF_TEST_DIR}/www/health/live"
  # One byte over the probe's 1 MiB bound: `fetch` must fail the transfer
  # (curl exit 63) instead of retaining the body.
  head -c 1048577 /dev/zero | tr '\0' 'x' > "${SELF_TEST_DIR}/www/oversized"
  python3 - "${SELF_TEST_DIR}/www" "${port_file}" <<'PY' &
import functools
import http.server
import socketserver
import sys


class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass


class QuietServer(socketserver.TCPServer):
    # The oversized-body case aborts the transfer mid-response, which makes the
    # handler's write fail; that is the fixture working, not an error to print.
    def handle_error(self, request, client_address):
        pass


handler = functools.partial(QuietHandler, directory=sys.argv[1])
with QuietServer(("127.0.0.1", 0), handler) as httpd:
    with open(sys.argv[2], "w", encoding="ascii") as handle:
        handle.write(str(httpd.server_address[1]))
    httpd.serve_forever()
PY
  SELF_TEST_PID=$!
  local waited=0
  while [[ ! -s "${port_file}" && "${waited}" -lt 100 ]]; do
    sleep 0.1
    waited=$((waited + 1))
  done
  [[ -s "${port_file}" ]] || { echo "FAIL: local HTTP server did not start"; exit 1; }
  port="$(cat "${port_file}")"

  expect_verdict() {
    local want="$1"
    local url="$2"
    local got
    # `--noproxy '*'`: the fixture is a local listener and `.invalid` tests this
    # host's DNS, so an `http_proxy`/`ALL_PROXY` in the caller must not be used.
    got="$(route_verdict "${url}" --noproxy '*')"
    # `want` may end in `*` where only the curl exit code is stable across
    # versions (the reported HTTP status of an aborted transfer is not).
    # shellcheck disable=SC2053
    if [[ "${got}" == ${want} ]]; then
      echo "ok    ${want} <- ${url}"
    else
      echo "FAIL  want=${want} got=${got} <- ${url}"
      failures=$((failures + 1))
    fi
  }

  # The fixture is a plain-HTTP loopback server, like the gateway's own
  # listener (TLS terminates at Cloudflare). Clear-text is intentional.
  expect_verdict exposed "http://127.0.0.1:${port}/health/live" # NOSONAR intentional plain-HTTP loopback fixture
  expect_verdict clear "http://127.0.0.1:${port}/absent" # NOSONAR intentional plain-HTTP loopback fixture
  expect_verdict dns-absent "http://no-such-deployment-probe.invalid/health/live" # NOSONAR intentional plain-HTTP loopback fixture
  # Port 1 is privileged and unused: curl cannot connect (exit 7, no status).
  expect_verdict "inconclusive:7:000" "http://127.0.0.1:1/health/live" # NOSONAR intentional plain-HTTP loopback fixture
  # The body bound: 1 MiB + 1 byte is refused, not loaded (curl exit 63).
  expect_verdict "inconclusive:63:*" "http://127.0.0.1:${port}/oversized" # NOSONAR intentional plain-HTTP loopback fixture

  # The curl floor is compared as integers, not as a decimal string: 8.10 is
  # NEWER than 8.4, so a decimal compare would refuse a supported curl.
  local fake_dir
  fake_dir="${SELF_TEST_DIR}/fake-bin"
  mkdir -p "${fake_dir}"
  if (printf '#!/bin/sh\necho "curl 8.3.0 (x86_64-pc-linux-gnu)"\n' > "${fake_dir}/curl" \
      && chmod +x "${fake_dir}/curl" \
      && PATH="${fake_dir}:${PATH}" require_curl) >/dev/null 2>&1; then
    echo "FAIL  curl 8.3.0 was accepted (the 1 MiB body bound does not hold there)"
    failures=$((failures + 1))
  else
    echo "ok    curl 8.3.0 is refused"
  fi
  if (printf '#!/bin/sh\necho "curl 8.10.0 (x86_64-pc-linux-gnu)"\n' > "${fake_dir}/curl" \
      && chmod +x "${fake_dir}/curl" \
      && PATH="${fake_dir}:${PATH}" require_curl) >/dev/null 2>&1; then
    echo "ok    curl 8.10.0 is accepted"
  else
    echo "FAIL  curl 8.10.0 was refused (major/minor compared as a decimal string?)"
    failures=$((failures + 1))
  fi

  if [[ "${failures}" -ne 0 ]]; then
    echo "external-probe self-test FAILED (${failures} case(s))" >&2
    exit 1
  fi
  echo "external-probe self-test passed"
}

require_curl

case "${1:-}" in
  --self-test)
    self_test
    exit 0
    ;;
  "") : ;;
  *) fail "usage: $0 [--self-test]" ;;
esac

: "${GATEWAY_HOST:?set GATEWAY_HOST, e.g. calendar.example.com}"
: "${GATEWAY_MAIL_DOMAIN:?set GATEWAY_MAIL_DOMAIN, e.g. example.com}"

AUTODISCOVER_HOST="autodiscover.${GATEWAY_MAIL_DOMAIN}"

for value in "${GATEWAY_HOST}" "${GATEWAY_MAIL_DOMAIN}"; do
  case "${value,,}" in
    *example.com*|*example.org*|*replace*|*your-*|*"<"*|*">"*)
      echo "FAIL: ${value} still looks like a placeholder; run this against the real deployment." >&2
      exit 2
      ;;
    *) : ;;
  esac
done

if [[ -n "${GATEWAY_USER:-}" ]]; then
  case "${GATEWAY_USER,,}" in
    *example.com*|*example.org*|*replace*|*"<"*|*">"*)
      echo "FAIL: GATEWAY_USER still looks like a placeholder; use a real mailbox." >&2
      exit 2
      ;;
    *) : ;;
  esac
fi

log "canonical host ${GATEWAY_HOST}: /health/live over HTTPS"
exit_code=0
fetch "https://${GATEWAY_HOST}/health/live" || exit_code=$?
[[ "${exit_code}" == "0" ]] \
  || fail "https://${GATEWAY_HOST}/health/live did not complete (curl exit ${exit_code}); check DNS and TLS"
[[ "${FETCH_STATUS}" == "200" ]] || fail "https://${GATEWAY_HOST}/health/live answered ${FETCH_STATUS}, expected 200"
[[ "${FETCH_BODY}" == "alive" ]] || fail "https://${GATEWAY_HOST}/health/live did not return the gateway liveness body"

log "canonical host ${GATEWAY_HOST}: Exchange protocol paths are forwarded (not only /health*)"
exit_code=0
fetch "https://${GATEWAY_HOST}/Microsoft-Server-ActiveSync" -X OPTIONS || exit_code=$?
[[ "${exit_code}" == "0" ]] \
  || fail "https://${GATEWAY_HOST}/Microsoft-Server-ActiveSync (OPTIONS) did not complete (curl exit ${exit_code}); the tunnel route may be limited to /health*"
# EAS `OPTIONS` is answered before authentication (200 + Allow/MS-ASProtocolVersions
# headers). A tunnel route limited to the health paths answers 404 here.
[[ "${FETCH_STATUS}" == "200" ]] \
  || fail "https://${GATEWAY_HOST}/Microsoft-Server-ActiveSync (OPTIONS) answered ${FETCH_STATUS}, expected 200: the canonical route must forward the protocol paths (and the edge must send X-Forwarded-Proto: https)"
exit_code=0
fetch "https://${GATEWAY_HOST}/EWS/Exchange.asmx" --data '' || exit_code=$?
[[ "${exit_code}" == "0" ]] \
  || fail "https://${GATEWAY_HOST}/EWS/Exchange.asmx did not complete (curl exit ${exit_code}); the tunnel route may be limited to /health*"
# An unauthenticated EWS request answers the gateway's Basic challenge.
[[ "${FETCH_STATUS}" == "401" ]] \
  || fail "https://${GATEWAY_HOST}/EWS/Exchange.asmx answered ${FETCH_STATUS}, expected the gateway's 401 challenge: the canonical route must forward the protocol paths"
log "canonical host forwards ActiveSync and EWS, not only the health paths"

log "autodiscover host ${AUTODISCOVER_HOST}: reachable over TLS"
if [[ -n "${GATEWAY_USER:-}" ]]; then
  # `&` is legal in a quoted local part and would break the XML unescaped.
  user_xml="${GATEWAY_USER//&/&amp;}"
  pox='<?xml version="1.0"?><Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006"><Request><EMailAddress>'"${user_xml}"'</EMailAddress><AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</AcceptableResponseSchema></Request></Autodiscover>'
  exit_code=0
  fetch "https://${AUTODISCOVER_HOST}/autodiscover/autodiscover.xml" \
    -H 'Content-Type: application/xml; charset=utf-8' --data "${pox}" || exit_code=$?
  [[ "${exit_code}" == "0" ]] \
    || fail "https://${AUTODISCOVER_HOST}/autodiscover/autodiscover.xml did not complete (curl exit ${exit_code}); check DNS and TLS"
  [[ "${FETCH_STATUS}" == "200" ]] \
    || fail "https://${AUTODISCOVER_HOST}/autodiscover/autodiscover.xml answered ${FETCH_STATUS}, expected 200"
  # The advertised endpoints MUST point at the canonical gateway: a stale or
  # differently configured gateway behind this hostname would otherwise pass.
  expected_as="<ASUrl>https://${GATEWAY_HOST}/Microsoft-Server-ActiveSync</ASUrl>"
  expected_ews="<EwsUrl>https://${GATEWAY_HOST}/EWS/Exchange.asmx</EwsUrl>"
  case "${FETCH_BODY}" in
    *"${expected_as}"*) : ;;
    *) fail "https://${AUTODISCOVER_HOST}/autodiscover/autodiscover.xml did not advertise ${expected_as}" ;;
  esac
  case "${FETCH_BODY}" in
    *"${expected_ews}"*) : ;;
    *) fail "https://${AUTODISCOVER_HOST}/autodiscover/autodiscover.xml did not advertise ${expected_ews}" ;;
  esac
  log "autodiscover advertises the canonical ${GATEWAY_HOST} endpoints"
else
  # Without a mailbox the gateway answers its own Autodiscover document (not a
  # Cloudflare no-route 404), which proves the host is routed, but it advertises
  # no endpoint URLs - so say so rather than imply they were checked.
  log "GATEWAY_USER is not set: the advertised ASUrl/EwsUrl are NOT verified"
  exit_code=0
  fetch "https://${AUTODISCOVER_HOST}/autodiscover/autodiscover.xml" || exit_code=$?
  [[ "${exit_code}" == "0" ]] \
    || fail "https://${AUTODISCOVER_HOST}/autodiscover/autodiscover.xml did not complete (curl exit ${exit_code}); check DNS and TLS"
  [[ "${FETCH_STATUS}" == "200" ]] \
    || fail "https://${AUTODISCOVER_HOST}/autodiscover/autodiscover.xml answered ${FETCH_STATUS}, expected 200"
  case "${FETCH_BODY}" in
    *"<Autodiscover"*) : ;;
    *) fail "https://${AUTODISCOVER_HOST}/autodiscover/autodiscover.xml did not return an Autodiscover response (host not routed?)" ;;
  esac
fi

log "public ingress denies /metrics on BOTH hostnames"
for host in "${GATEWAY_HOST}" "${AUTODISCOVER_HOST}"; do
  exit_code=0
  fetch "https://${host}/metrics" || exit_code=$?
  [[ "${exit_code}" == "0" ]] \
    || fail "https://${host}/metrics did not complete (curl exit ${exit_code}); cannot prove the deny"
  # 404 is the shipped cloudflared path rule; 403 is an equivalent WAF/Access
  # deny. Anything else (200 in particular) exposes the unauthenticated surface.
  case "${FETCH_STATUS}" in
    403 | 404) : ;;
    *) fail "https://${host}/metrics answered ${FETCH_STATUS}; the public ingress must deny it (404/403)" ;;
  esac
done

log "bare root domain is not routed to the gateway"
check_not_routed "root domain" "https://${GATEWAY_MAIL_DOMAIN}/health/live"

log "no wildcard host exposure (an unlisted subdomain must not reach the gateway)"
probe_host="roadmap-probe-$$.${GATEWAY_MAIL_DOMAIN}"
check_not_routed "wildcard" "https://${probe_host}/health/live"

echo "external HTTPS deployment probe passed for ${GATEWAY_HOST} and ${AUTODISCOVER_HOST}"
