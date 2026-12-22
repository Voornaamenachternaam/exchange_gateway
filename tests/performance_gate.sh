#!/usr/bin/env bash
# Performance gate (ADDITIONAL_TESTS A5).
#
# Boots the release binary against a stub JMAP session backend, then drives a
# fixed, concurrent request load through the unauthenticated AND authenticated
# HTTP surface and asserts:
#   * zero transport errors AND zero unexpected statuses (every response must
#     match the status the same endpoint returned in a pre-load baseline probe,
#     so a rate-limited or error-path run cannot pass as healthy),
#   * a p95 latency budget,
#   * bounded process memory growth across the run (a per-request leak shows up
#     as RSS growth).
#
# Endpoints under load: `/health/live`, an Autodiscover XML request (parser +
# renderer) and an AUTHENTICATED EWS `GetServerTimeZones` request (Basic auth ->
# JMAP credential probe -> SOAP parse -> XML render). The stub answers the
# session probe with a minimal valid RFC 8621 §2 session, so the authenticated
# path is exercised without a live mail server. EAS Ping/Sync and the binary
# MAPI ROP chain still require the A2 live-Stalwart fixture (see
# ADDITIONAL_TESTS A5).
#
# This is deliberately a coarse, CI-stable gate (a few hundred milliseconds),
# not a micro-benchmark. The Criterion benches (benches/hot_paths.rs) cover the
# per-function timings; this proves the assembled process stays healthy and
# does not leak under sustained load.
#
# Tunables (env): PERF_REQUESTS (default 4000), PERF_CONCURRENCY (32),
# PERF_P95_MS (250), PERF_MAX_RSS_GROWTH_MB (64), GATEWAY_BIN.
set -euo pipefail

GATEWAY_BIN="${GATEWAY_BIN:-target/release/exchange_gateway}"
PERF_REQUESTS="${PERF_REQUESTS:-4000}"
PERF_CONCURRENCY="${PERF_CONCURRENCY:-32}"
PERF_P95_MS="${PERF_P95_MS:-250}"
PERF_MAX_RSS_GROWTH_MB="${PERF_MAX_RSS_GROWTH_MB:-64}"

if [[ ! -x "${GATEWAY_BIN}" ]]; then
  echo "missing ${GATEWAY_BIN}; run: cargo build --release --locked --bin exchange_gateway" >&2
  exit 2
fi

WORKDIR="$(mktemp -d)"
PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
STUB_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
LOG="${WORKDIR}/gateway.log"
STUB_LOG="${WORKDIR}/stub.log"
DB="${WORKDIR}/gateway.db"

# Authenticated-surface stub (A5). The EWS handler is only reachable WITH
# credentials, and the gateway verifies them against its JMAP backend, so the
# gate answers the RFC 8621 §2 session probe with a minimal valid session. That
# lets the load drive a REAL authenticated EWS handler (SOAP parse + XML
# render, behind the per-request auth funnel) without a live mail server. Every
# non-session JMAP call answers an empty method-response list, so a handler that
# tries to reach the backend still gets a well-formed answer.
python3 - "${STUB_PORT}" >"${STUB_LOG}" 2>&1 <<'PY' &
import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port = int(sys.argv[1])
base = f"http://127.0.0.1:{port}"
session = {
    "apiUrl": f"{base}/jmap/",
    "downloadUrl": f"{base}/jmap/download/{{accountId}}/{{blobId}}",
    "uploadUrl": f"{base}/jmap/upload/{{accountId}}/",
    "eventSourceUrl": (
        f"{base}/jmap/eventsource/?types={{types}}&closeafter={{closeafter}}&ping={{ping}}"
    ),
    "state": "stub-state",
    "username": "perf@example.com",
    "accounts": {
        "a": {
            "name": "perf@example.com",
            "isPersonal": True,
            "isReadOnly": False,
            "accountCapabilities": {},
        }
    },
    "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
    "capabilities": {
        "urn:ietf:params:jmap:core": {},
        "urn:ietf:params:jmap:mail": {},
        "urn:ietf:params:jmap:submission": {},
    },
}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):  # keep the gate log quiet
        pass

    def _send(self, code, payload):
        data = payload.encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):  # noqa: N802 - http.server protocol
        if self.path.rstrip("/").endswith("/session"):
            self._send(200, json.dumps(session))
        else:
            self._send(404, "{}")

    def do_POST(self):  # noqa: N802 - http.server protocol
        # Drain the body so the keep-alive connection stays in sync.
        length = int(self.headers.get("Content-Length") or 0)
        if length:
            self.rfile.read(length)
        self._send(200, json.dumps({"methodResponses": [], "sessionState": "stub-state"}))


ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
PY
STUB_PID=$!

export GATEWAY_BIND="127.0.0.1:${PORT}"
export GATEWAY_MAIL_DOMAIN="example.com"
export GATEWAY_HOST="calendar.example.com"
export GATEWAY_DATABASE_PATH="${DB}"
export GATEWAY_HMAC_SECRET="$(python3 -c 'import secrets; print(secrets.token_hex(32))')"
# The stub above is a reachable JMAP backend for the credential probe; no
# handler that needs real mail data is exercised by this gate.
export GATEWAY_JMAP_BASE="http://127.0.0.1:${STUB_PORT}/jmap"
# The gate measures the request path, not the rate limiter: at the default
# budget the concurrency below would answer 429 for part of the run and the
# latency/RSS numbers would describe the limiter instead of the handlers. The
# gate also asserts the exact baseline status per endpoint, so a limiter (or
# any other unexpected status) fails it rather than being counted as success.
export GATEWAY_RATE_LIMIT_ENABLED="false"
export RUST_LOG="error"

"${GATEWAY_BIN}" >"${LOG}" 2>&1 &
PID=$!
cleanup() {
  kill "${PID}" >/dev/null 2>&1 || true
  wait "${PID}" >/dev/null 2>&1 || true
  kill "${STUB_PID}" >/dev/null 2>&1 || true
  wait "${STUB_PID}" >/dev/null 2>&1 || true
  rm -rf "${WORKDIR}"
}
trap cleanup EXIT

# The gateway's first authenticated request probes the stub; make sure it is
# listening before the gateway (or the baseline probe) can need it.
for _ in $(seq 1 100); do
  if curl -fsS -o /dev/null --max-time 2 "http://127.0.0.1:${STUB_PORT}/jmap/session"; then break; fi
  sleep 0.1
done
curl -fsS -o /dev/null --max-time 2 "http://127.0.0.1:${STUB_PORT}/jmap/session" \
  || { echo "authenticated-surface stub never became ready" >&2; cat "${STUB_LOG}" >&2; exit 1; }

BASE="http://127.0.0.1:${PORT}"
for _ in $(seq 1 120); do
  if curl -fsS -o /dev/null --max-time 2 "${BASE}/health/live"; then break; fi
  if ! kill -0 "${PID}" 2>/dev/null; then
    echo "gateway exited during startup" >&2
    cat "${LOG}" >&2
    exit 1
  fi
  sleep 0.5
done
curl -fsS -o /dev/null --max-time 2 "${BASE}/health/live" || { echo "gateway never became live" >&2; cat "${LOG}" >&2; exit 1; }

rss_kb() {
  # statm field 2 is resident pages; 4 KiB pages on the runners.
  local pages
  pages="$(awk '{print $2}' "/proc/${PID}/statm")"
  echo $(( pages * 4 ))
}

# Warm up so first-request allocation and lazy init are not counted as growth.
for _ in $(seq 1 50); do curl -fsS -o /dev/null "${BASE}/health/live" || true; done
RSS_BEFORE="$(rss_kb)"

echo "driving ${PERF_REQUESTS} requests at concurrency ${PERF_CONCURRENCY} against ${BASE}"
python3 - "${BASE}" "${PERF_REQUESTS}" "${PERF_CONCURRENCY}" "${PERF_P95_MS}" <<'PY'
import base64
import http.client
import json
import sys
import threading
import time
from urllib.parse import urlparse

base, requests, concurrency, p95_budget_ms = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), float(sys.argv[4])
if requests <= 0 or concurrency <= 0:
    print(
        f"::error::PERF_REQUESTS ({requests}) and PERF_CONCURRENCY ({concurrency}) "
        "must both be positive",
        file=sys.stderr,
    )
    sys.exit(1)
parsed = urlparse(base)
host, port = parsed.hostname, parsed.port

# A malformed Autodiscover body exercises a real parser + XML renderer without
# needing a backend; /health/live exercises the bare HTTP stack; the
# authenticated EWS `GetServerTimeZones` request exercises the whole
# authenticated protocol path (Basic auth -> JMAP credential probe -> SOAP
# parse -> XML render) against the stub backend.
autodiscover_body = (
    b"<?xml version=\"1.0\"?><Autodiscover xmlns=\"http://schemas.microsoft.com/"
    b"exchange/autodiscover/outlook/requestschema/2006\"><Request><EMailAddress>"
    b"user@example.com</EMailAddress><AcceptableResponseSchema>"
    b"http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a"
    b"</AcceptableResponseSchema></Request></Autodiscover>"
)
ews_body = (
    b"<?xml version=\"1.0\" encoding=\"utf-8\"?>"
    b"<soap:Envelope xmlns:soap=\"http://schemas.xmlsoap.org/soap/envelope/\" "
    b"xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\" "
    b"xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\">"
    b"<soap:Header><t:RequestServerVersion Version=\"Exchange2013\"/></soap:Header>"
    b"<soap:Body><m:GetServerTimeZones ReturnFullTimeZoneData=\"false\"/></soap:Body>"
    b"</soap:Envelope>"
)
EWS_AUTH = "Basic " + base64.b64encode(b"perf@example.com:perf-password").decode()

latencies = []
errors = 0
lock = threading.Lock()
# Every requested request runs: the remainder is handed to the first workers.
# A plain `requests // concurrency` drops it, and with concurrency > requests it
# is 0 for everyone — an empty sample would report p95=0 and pass the gate
# without touching either endpoint.
per_thread, remainder = divmod(requests, concurrency)
start = time.perf_counter()

AD_HEADERS = {"Content-Type": "text/xml", "Content-Length": str(len(autodiscover_body))}
EWS_HEADERS = {
    "Content-Type": "text/xml; charset=utf-8",
    "Content-Length": str(len(ews_body)),
    "Authorization": EWS_AUTH,
    # The gateway refuses EWS over a non-TLS connection unless the TLS
    # terminator says otherwise; production EWS is always https, so the gate
    # sends what the proxy sends instead of weakening the config.
    "X-Forwarded-Proto": "https",
}


def probe(method, path, body, headers):
    conn = http.client.HTTPConnection(host, port, timeout=10)
    try:
        conn.request(method, path, body=body, headers=headers)
        resp = conn.getresponse()
        resp.read()
        return resp.status
    finally:
        conn.close()


# Baseline status per endpoint, measured BEFORE the load. Every load response
# must match it exactly: a 429 from the rate limiter, a 401, or any 5xx is a
# failure, so the latency numbers can only describe the handlers the gate means
# to exercise. A non-2xx baseline means the gate is measuring the wrong surface.
EXPECTED = {
    "/health/live": probe("GET", "/health/live", None, {}),
    "/autodiscover/autodiscover.xml": probe(
        "POST", "/autodiscover/autodiscover.xml", autodiscover_body, AD_HEADERS
    ),
    "/EWS/Exchange.asmx": probe("POST", "/EWS/Exchange.asmx", ews_body, EWS_HEADERS),
}
if (
    EXPECTED["/health/live"] != 200
    or not (200 <= EXPECTED["/autodiscover/autodiscover.xml"] < 300)
    or EXPECTED["/EWS/Exchange.asmx"] != 200
):
    print(
        f"::error::unexpected baseline status {EXPECTED}; the gate would measure "
        "an error path instead of the handlers",
        file=sys.stderr,
    )
    sys.exit(1)


def worker(index):
    global errors
    local = []
    local_errors = 0
    count = per_thread + (1 if index < remainder else 0)
    for i in range(count):
        # Rotate the three endpoints by the GLOBAL request ordinal. A
        # worker-local index leaves every worker on `i=0` when each one runs a
        # single request (PERF_REQUESTS == PERF_CONCURRENCY), so the whole load
        # would hit `/health/live` and the other endpoints would see only their
        # baseline probe. `index + i * concurrency` is a bijection over
        # 0..requests.
        ordinal = index + i * concurrency
        selector = ordinal % 3
        if selector == 0:
            method, path, body, headers = "GET", "/health/live", None, {}
        elif selector == 1:
            method, path, body, headers = (
                "POST",
                "/autodiscover/autodiscover.xml",
                autodiscover_body,
                AD_HEADERS,
            )
        else:
            method, path, body, headers = (
                "POST",
                "/EWS/Exchange.asmx",
                ews_body,
                EWS_HEADERS,
            )
        begin = time.perf_counter()
        try:
            conn = http.client.HTTPConnection(host, port, timeout=10)
            conn.request(method, path, body=body, headers=headers)
            resp = conn.getresponse()
            resp.read()
            conn.close()
            if resp.status != EXPECTED[path]:
                local_errors += 1
        except Exception:
            local_errors += 1
        local.append((time.perf_counter() - begin) * 1000.0)
    with lock:
        latencies.extend(local)
        errors += local_errors

threads = [threading.Thread(target=worker, args=(i,)) for i in range(concurrency)]
for t in threads:
    t.start()
for t in threads:
    t.join()

elapsed = time.perf_counter() - start
latencies.sort()
count = len(latencies)
if count != requests:
    print(
        f"::error::completed {count} of {requests} requested request(s)",
        file=sys.stderr,
    )
    sys.exit(1)
p50 = latencies[count // 2] if count else 0
p95 = latencies[int(count * 0.95)] if count else 0
p99 = latencies[min(count - 1, int(count * 0.99))] if count else 0
summary = {
    "requests": count,
    "errors": errors,
    "elapsed_s": round(elapsed, 3),
    "rps": round(count / elapsed, 1) if elapsed else 0,
    "p50_ms": round(p50, 2),
    "p95_ms": round(p95, 2),
    "p99_ms": round(p99, 2),
    "max_ms": round(latencies[-1], 2) if count else 0,
}
print(json.dumps(summary))
failed = False
if errors:
    print(f"::error::{errors} request(s) failed", file=sys.stderr)
    failed = True
if p95 > p95_budget_ms:
    print(f"::error::p95 {p95:.1f}ms exceeds budget {p95_budget_ms}ms", file=sys.stderr)
    failed = True
sys.exit(1 if failed else 0)
PY

RSS_AFTER="$(rss_kb)"
GROWTH_MB=$(( (RSS_AFTER - RSS_BEFORE) / 1024 ))
echo "RSS before=${RSS_BEFORE}kB after=${RSS_AFTER}kB growth=${GROWTH_MB}MiB (budget ${PERF_MAX_RSS_GROWTH_MB}MiB)"
if [[ "${GROWTH_MB}" -gt "${PERF_MAX_RSS_GROWTH_MB}" ]]; then
  echo "::error::RSS grew ${GROWTH_MB}MiB, exceeding the ${PERF_MAX_RSS_GROWTH_MB}MiB budget" >&2
  exit 1
fi
echo "performance gate passed"
