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
#   * the autodiscover host returns the gateway's Autodiscover document over TLS,
#   * the unauthenticated `/metrics` surface is denied at the public ingress on
#     BOTH hostnames (ROADMAP item 21 / cloudflared `^/metrics$` rule),
#   * the bare root domain is NOT routed to the gateway, and an unlisted
#     subdomain does not reach it either (no wildcard host exposure).
#
# Required env:
#   GATEWAY_HOST          public EAS/EWS host, e.g. calendar.example.com
#   GATEWAY_MAIL_DOMAIN   root/mail domain,      e.g. example.com
# Optional:
#   GATEWAY_USER          if set, the Autodiscover POX body is asserted to
#                         advertise the gateway's EWS/ActiveSync endpoints.
set -euo pipefail

: "${GATEWAY_HOST:?set GATEWAY_HOST, e.g. calendar.example.com}"
: "${GATEWAY_MAIL_DOMAIN:?set GATEWAY_MAIL_DOMAIN, e.g. example.com}"

AUTODISCOVER_HOST="autodiscover.${GATEWAY_MAIL_DOMAIN}"

fail() { echo "::error::$*" >&2; exit 1; }
log() { echo "[external-probe] $*" >&2; }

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

# http_code URL [extra curl args...] -> status code (000 on a transport error).
http_code() {
  local url="$1"
  shift
  curl -sS -o /dev/null -w '%{http_code}' --connect-timeout 10 --max-time 30 "$@" "${url}" 2>/dev/null || true
}

# body_of URL [extra curl args...] -> response body (empty on a transport error).
body_of() {
  local url="$1"
  shift
  curl -sS --connect-timeout 10 --max-time 30 "$@" "${url}" 2>/dev/null || true
}

log "canonical host ${GATEWAY_HOST}: /health/live over HTTPS"
code="$(http_code "https://${GATEWAY_HOST}/health/live")"
[[ "${code}" == "200" ]] || fail "https://${GATEWAY_HOST}/health/live answered ${code}, expected 200"
body="$(body_of "https://${GATEWAY_HOST}/health/live")"
[[ "${body}" == "alive" ]] || fail "https://${GATEWAY_HOST}/health/live did not return the gateway liveness body"

log "autodiscover host ${AUTODISCOVER_HOST}: reachable over TLS"
if [[ -n "${GATEWAY_USER:-}" ]]; then
  # `&` is legal in a quoted local part and would break the XML unescaped.
  user_xml="${GATEWAY_USER//&/&amp;}"
  pox='<?xml version="1.0"?><Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006"><Request><EMailAddress>'"${user_xml}"'</EMailAddress><AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</AcceptableResponseSchema></Request></Autodiscover>'
  ad_body="$(body_of "https://${AUTODISCOVER_HOST}/autodiscover/autodiscover.xml" \
    -H 'Content-Type: application/xml; charset=utf-8' --data "${pox}")"
  case "${ad_body}" in
    *"<ASUrl>"*|*"<EwsUrl>"*) : ;;
    *) fail "https://${AUTODISCOVER_HOST}/autodiscover/autodiscover.xml did not advertise the gateway endpoints" ;;
  esac
else
  # Without a mailbox, require the gateway's Autodiscover document (not a
  # Cloudflare no-route 404), which proves the host is actually routed.
  ad_body="$(body_of "https://${AUTODISCOVER_HOST}/autodiscover/autodiscover.xml")"
  case "${ad_body}" in
    *"<Autodiscover"*) : ;;
    *) fail "https://${AUTODISCOVER_HOST}/autodiscover/autodiscover.xml did not return an Autodiscover response (host not routed?)" ;;
  esac
fi

log "public ingress denies /metrics on BOTH hostnames"
for host in "${GATEWAY_HOST}" "${AUTODISCOVER_HOST}"; do
  code="$(http_code "https://${host}/metrics")"
  # 404 is the shipped cloudflared path rule; 403 is an equivalent WAF/Access
  # deny. Anything else (200 in particular) exposes the unauthenticated surface.
  case "${code}" in
    403 | 404) : ;;
    *) fail "https://${host}/metrics answered ${code}; the public ingress must deny it (404/403)" ;;
  esac
done

log "bare root domain is not routed to the gateway"
root_body="$(body_of "https://${GATEWAY_MAIL_DOMAIN}/health/live")"
if [[ "${root_body}" == "alive" ]]; then
  fail "https://${GATEWAY_MAIL_DOMAIN}/health/live served the gateway; do not create a root-domain route"
fi

log "no wildcard host exposure (an unlisted subdomain must not reach the gateway)"
probe_host="roadmap-probe-$$.${GATEWAY_MAIL_DOMAIN}"
wild_body="$(body_of "https://${probe_host}/health/live")"
if [[ "${wild_body}" == "alive" ]]; then
  fail "https://${probe_host}/health/live served the gateway; a wildcard route exposes unlisted hostnames"
fi

echo "external HTTPS deployment probe passed for ${GATEWAY_HOST} and ${AUTODISCOVER_HOST}"
