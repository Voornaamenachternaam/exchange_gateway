# tests/outlook_cloudflare_smoke.sh
#!/usr/bin/env bash
set -euo pipefail

: "${GATEWAY_BASE_URL:?set GATEWAY_BASE_URL, e.g. https://mail.example.com}"
: "${GATEWAY_USER:?set GATEWAY_USER}"
: "${GATEWAY_PASS:?set GATEWAY_PASS}"

# Refuse to run against a template placeholder: Autodiscover would advertise an
# unresolvable URL and every probe below would fail for the wrong reason. The
# gateway logs the same condition as a startup warning (is_placeholder_host).
case "${GATEWAY_BASE_URL,,}" in
  *example.com*|*example.org*|*replace*|*your-*)
    echo "FAIL: GATEWAY_BASE_URL still looks like a placeholder (${GATEWAY_BASE_URL})." >&2
    echo "      Set it to the public gateway hostname, e.g. https://calendar.acme.nl" >&2
    exit 2
    ;;
esac

# Restore-only mode (`SMOKE_RESTORE_DIR=<dir>`): replay the snapshots a FAILED
# run kept instead of starting a new run. A fresh run cannot do that — it would
# snapshot the mailbox the failed run may have left mutated.
#
# The scratch directory is allocated only AFTER the restore directory is
# validated and the lock is acquired: those exits happen before the EXIT trap
# is installed, so creating it earlier would leak a directory per rejected
# invocation. Lock contention must never remove the operator's recovery
# directory, so the two paths are kept separate.
restore_dir=""
if [[ -n "${SMOKE_RESTORE_DIR:-}" ]]; then
  [[ -d "${SMOKE_RESTORE_DIR}" ]] || {
    echo "FAIL: SMOKE_RESTORE_DIR (${SMOKE_RESTORE_DIR}) is not a directory." >&2
    exit 2
  }
  restore_dir="${SMOKE_RESTORE_DIR%/}"
fi

# Serialize smoke runs PER MAILBOX. Two overlapping runs capture each other's
# smoke reply (and each other's Sieve/vacation state) and can restore a stale
# snapshot, leaving the mailbox with the smoke text. The lock is held until the
# process exits (the kernel closes fd 9), which is AFTER the EXIT trap restores.
# Serialization requires flock(1) AND a shared lock directory (TMPDIR): runs
# with different TMPDIR values use different lock files.
if command -v flock >/dev/null 2>&1; then
  smoke_lock_file="${TMPDIR:-/tmp}/exchange-gateway-smoke-$(printf '%s' "${GATEWAY_USER}" | sha256sum | cut -c1-16).lock"
  if ! exec 9>"${smoke_lock_file}"; then
    echo "FAIL: cannot open the smoke lock ${smoke_lock_file}" >&2
    exit 2
  fi
  if ! flock -n 9; then
    echo "FAIL: another smoke run for ${GATEWAY_USER} holds ${smoke_lock_file}." >&2
    echo "      Smoke runs mutate real mailbox state, so they are serialized; retry when it finishes." >&2
    exit 2
  fi
else
  echo "WARNING: flock(1) not found; smoke runs for the same mailbox are NOT serialized" >&2
fi

if [[ -n "${restore_dir}" ]]; then
  TMP_DIR="${restore_dir}"
else
  TMP_DIR="$(mktemp -d)"
fi

# The mutation probe toggles the user's out-of-office settings. Whatever they
# were before the run is captured here and written back on exit (including on
# failure), so a smoke run never leaves a real mailbox with a smoke reply.
oof_restore_payload=""
# Reused literals (SonarQube S1192).
HTTP_CODE_FMT='%{http_code}'
EAS_STATUS_OK='<Status>1</Status>'
# Every request carries a CONNECT and a TOTAL deadline. Without them a request
# that commits its mutation but then stalls mid-response would leave the shell
# blocked inside curl with the rollback handler unreachable — the mailbox keeps
# the smoke OOF reply and the user's rules stay deactivated until an operator
# notices. A timeout fails the curl, which runs the EXIT handler.
CURL_DEADLINE=(--connect-timeout 5 --max-time 60)
# The `<Get>` payload of a captured OOF response, i.e. what the restore replays.
oof_payload_from_response_file() {
  python3 - "$1" <<'PY'
import re
import sys

data = open(sys.argv[1]).read()
match = re.search(r"<Get>(.*?)</Get>", data, re.S)
print(match.group(1).strip() if match else "")
PY
}

restore_oof_on_exit() {
  [[ "${oof_restore_pending}" == "1" ]] || return 0
  if [[ -z "${oof_restore_payload}" ]]; then
    echo "FAIL: the OOF restore is pending but no pre-run payload was captured" >&2
    return 1
  fi
  log "Restoring the pre-run OOF settings"
  # The enabled STATE lives in <OofState>; the per-audience <Enabled> flag is
  # re-derived by the gateway on every Get, so a Get payload captured while OOF
  # was OFF carries <Enabled>0</Enabled> and the gateway's Set parser would
  # DROP that OofMessage (and its reply text). Force the flag on so the
  # captured replies survive the replay; OofState still decides whether OOF is
  # actually enabled. A mailbox that had NO reply replays an empty ReplyMessage,
  # which the gateway now writes as an explicit null so the smoke text is
  # cleared rather than left behind in the backend.
  local restore_payload="${oof_restore_payload//<Enabled>0<\/Enabled>/<Enabled>1<\/Enabled>}"
  local attempt body
  for attempt in 1 2 3; do
    body="$(curl -sS --connect-timeout 5 --max-time 30 "${auth[@]}" \
      -H 'Content-Type: application/xml; charset=utf-8' \
      --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><Settings xmlns=\"Settings:\"><Oof><Set>${restore_payload}</Set></Oof></Settings>" \
      "${base}/Microsoft-Server-ActiveSync?Cmd=Settings&User=${GATEWAY_USER}&DeviceId=smoke-device&DeviceType=Outlook" 2>/dev/null)" || body=""
    # A rejected OOF Set can answer HTTP 200 with an outer <Status>1</Status>
    # but <Oof><Status>6</Status>: the bare outer status is not enough, or the
    # snapshot would be dropped while the mailbox keeps the smoke reply. Require
    # the Oof section itself to report 1.
    if printf '%s' "${body}" | python3 -c 'import re,sys; sys.exit(0 if re.search(r"<Oof>\s*<Status>1</Status>", sys.stdin.read()) else 1)'; then
      oof_restore_pending=0
      if ! mark_restored "${RESTORE_MARKER_OOF}"; then
        echo "FAIL: the OOF settings were restored but the completion marker ${RESTORE_MARKER_OOF} could not be written; the snapshot is kept — reconcile the mailbox by hand before any replay" >&2
        return 1
      fi
      return 0
    fi
    sleep 1
  done
  echo "FAIL: could not restore the pre-run OOF settings after 3 attempts; the mailbox may still hold the smoke OOF reply (last response: ${body})" >&2
  return 1
}

auth=(-u "${GATEWAY_USER}:${GATEWAY_PASS}")
base="${GATEWAY_BASE_URL%/}"

# Stalwart keeps exactly ONE active Sieve script. The OOF probe below toggles
# the managed vacation script, and Stalwart v1.1.0 does NOT remember the
# previously active script: enabling OOF deactivates the user's rules script
# and disabling OOF clears the active id outright. Capture the active script
# before the probe and restore it afterwards, or a smoke run would leave the
# user's inbox rules silently disabled. Both halves need direct JMAP access.
#
# `*_capture_done` means the SNAPSHOT is known; `*_restore_pending` means a
# restore must run. They are deliberately separate: capturing a snapshot is
# not evidence that anything was written, so a read-only run (a probe that
# fails before the first OOF Set) must not replay it over the live mailbox.
# The pending flags are armed immediately before the first OOF Set.
sieve_capture_done=0
sieve_snapshot_ok=0
sieve_active_id=""
sieve_restore_pending=0

vacation_capture_done=0
vacation_snapshot_file=""
vacation_restore_pending=0

oof_restore_pending=0

# Completion markers let a restore-only retry skip the restores that already
# succeeded, so a later operator edit is never overwritten by a stale snapshot.
RESTORE_MARKER_OOF="${TMP_DIR}/.restored-oof"
RESTORE_MARKER_VACATION="${TMP_DIR}/.restored-vacation"
RESTORE_MARKER_SIEVE="${TMP_DIR}/.restored-sieve"

# Write the completion marker for a restore that just succeeded. Returns
# non-zero when the marker cannot be written: the caller must then FAIL the run
# (keeping the snapshot) instead of leaving a restored-but-unmarked directory
# that a later retry would replay over an operator's newer settings.
mark_restored() {
  : >"$1" 2>/dev/null || return 1
  return 0
}

sieve_jmap_ready() {
  [[ -n "${STALWART_JMAP_URL:-}" ]]
}

# The resolved JMAP base (see `resolve_jmap_base`).
jmap_base_url=""

# Resolve the JMAP session endpoint once per run.
#
# Stalwart v1.1.0 serves the session at `<origin>/jmap/session`, so an operator
# who passes the bare origin (`http://127.0.0.1:8080`) would otherwise request
# `/session` and get a 404 before any probe runs. A value that already answers
# (custom mount, or an explicit `/jmap` suffix) is used as given.
resolve_jmap_base() {
  [[ -n "${jmap_base_url}" ]] && return 0
  local root="${STALWART_JMAP_URL%/}"
  local candidate
  for candidate in "${root}" "${root}/jmap"; do
    if curl -fsS -o /dev/null --connect-timeout 5 --max-time 10 \
      -u "${STALWART_USER:-${GATEWAY_USER}}:${STALWART_PASS:-${GATEWAY_PASS}}" \
      "${candidate}/session"; then
      jmap_base_url="${candidate}"
      return 0
    fi
  done
  return 1
}

# Print the id of the currently active Sieve script.
#
# Exit status — the caller MUST tell these apart, because "the lookup failed"
# and "no script is active" need OPPOSITE handling (a failed snapshot replayed
# as "nothing was active" would deactivate the user's rules):
#   0  the lookup succeeded (stdout = the active id, empty when none is active)
#   3  the session advertises no Sieve capability: nothing to snapshot
#   *  any other status: the snapshot is NOT available
capture_active_sieve_script() {
  sieve_jmap_ready || return 3
  resolve_jmap_base || return 1
  local jmap_base="${jmap_base_url}"
  local user="${STALWART_USER:-${GATEWAY_USER}}"
  local pass="${STALWART_PASS:-${GATEWAY_PASS}}"
  curl -fsS -u "${user}:${pass}" --connect-timeout 5 --max-time 15 \
    "${jmap_base}/session" >"${TMP_DIR}/sieve-session.json" || return 1
  SMOKE_JMAP_USER="${user}" SMOKE_JMAP_PASS="${pass}" \
    python3 - "${jmap_base}" "${TMP_DIR}/sieve-session.json" <<'PY'
import base64, json, os, sys, urllib.request

jmap_base, session_file = sys.argv[1:3]
session = json.load(open(session_file))
cap = "urn:ietf:params:jmap:sieve"
account = session.get("primaryAccounts", {}).get(cap)
if cap not in session.get("capabilities", {}) or not account:
    raise SystemExit(3)
api = session["apiUrl"]
if not api.startswith(("http://", "https://")):
    api = jmap_base.rsplit("/", 1)[0] + api
auth = base64.b64encode(
    f'{os.environ["SMOKE_JMAP_USER"]}:{os.environ["SMOKE_JMAP_PASS"]}'.encode()
).decode()
request = urllib.request.Request(
    api,
    data=json.dumps({
        "using": ["urn:ietf:params:jmap:core", cap],
        "methodCalls": [[
            "SieveScript/get",
            {"accountId": account, "properties": ["id", "name", "isActive"]},
            "g",
        ]],
    }).encode(),
    headers={"Authorization": f"Basic {auth}", "Content-Type": "application/json"},
)
with urllib.request.urlopen(request) as response:
    body = json.load(response)
answered = False
for name, args, _ in body.get("methodResponses", []):
    if name == "error":
        raise SystemExit(f"SieveScript/get rejected: {args}")
    if name != "SieveScript/get":
        continue
    if "list" not in args:
        raise SystemExit(f"SieveScript/get returned no list: {args}")
    answered = True
    for script in args["list"]:
        if script.get("isActive"):
            print(script["id"])
if not answered:
    raise SystemExit("SieveScript/get returned no method response")
PY
}

# Capture the pre-run Sieve state. `sieve_snapshot_ok` means the state is
# KNOWN; `sieve_capture_done` means the snapshot file is available to replay.
# The restore itself is armed separately, just before the first OOF Set.
capture_sieve_snapshot() {
  local out="" status=0
  out="$(capture_active_sieve_script)" || status=$?
  case "${status}" in
    0)
      sieve_active_id="${out}"
      # Persisted so a restore-only run can replay this half of the snapshot.
      printf '%s' "${sieve_active_id}" >"${TMP_DIR}/sieve-active.txt"
      sieve_capture_done=1
      sieve_snapshot_ok=1
      ;;
    3)
      log "Sieve: the JMAP session advertises no Sieve capability; there is no active script to snapshot"
      sieve_capture_done=0
      sieve_snapshot_ok=1
      ;;
    *)
      echo "WARNING: could not read the active Sieve script (status ${status}); the mutation probe will be skipped" >&2
      sieve_capture_done=0
      sieve_snapshot_ok=0
      ;;
  esac
}

# Snapshot the COMPLETE vacation response (RFC 8621 §8) into a JSON file.
#
# The EAS `Settings` Get only exposes OofState and the per-audience replies, so
# replaying it cannot restore `subject`, `textBody`, `htmlBody`, `fromDate` or
# `toDate`: a run that enabled OOF would leave the smoke text (or a cleared
# schedule) behind. Same exit-status contract as the Sieve snapshot.
capture_vacation_response() {
  sieve_jmap_ready || return 3
  resolve_jmap_base || return 1
  local jmap_base="${jmap_base_url}"
  local user="${STALWART_USER:-${GATEWAY_USER}}"
  local pass="${STALWART_PASS:-${GATEWAY_PASS}}"
  curl -fsS -u "${user}:${pass}" --connect-timeout 5 --max-time 15 \
    "${jmap_base}/session" >"${TMP_DIR}/vacation-session.json" || return 1
  SMOKE_JMAP_USER="${user}" SMOKE_JMAP_PASS="${pass}" \
    python3 - "${jmap_base}" "${TMP_DIR}/vacation-session.json" "${TMP_DIR}/vacation-snapshot.json" <<'PY'
import base64, json, os, sys, urllib.request

jmap_base, session_file, out_file = sys.argv[1:4]
session = json.load(open(session_file))
cap = "urn:ietf:params:jmap:vacationresponse"
account = session.get("primaryAccounts", {}).get(cap)
if cap not in session.get("capabilities", {}) or not account:
    raise SystemExit(3)
api = session["apiUrl"]
if not api.startswith(("http://", "https://")):
    api = jmap_base.rsplit("/", 1)[0] + api
auth = base64.b64encode(
    f'{os.environ["SMOKE_JMAP_USER"]}:{os.environ["SMOKE_JMAP_PASS"]}'.encode()
).decode()
request = urllib.request.Request(
    api,
    data=json.dumps({
        "using": ["urn:ietf:params:jmap:core", cap],
        "methodCalls": [["VacationResponse/get", {"accountId": account, "ids": ["singleton"]}, "g"]],
    }).encode(),
    headers={"Authorization": f"Basic {auth}", "Content-Type": "application/json"},
)
with urllib.request.urlopen(request) as response:
    body = json.load(response)
answered = False
for name, args, _ in body.get("methodResponses", []):
    if name == "error":
        raise SystemExit(f"VacationResponse/get rejected: {args}")
    if name != "VacationResponse/get":
        continue
    answered = True
    entries = args.get("list") or []
    if not entries:
        raise SystemExit("VacationResponse/get returned no singleton")
    snapshot = dict(entries[0])
    snapshot.pop("id", None)
    with open(out_file, "w") as handle:
        json.dump(snapshot, handle)
if not answered:
    raise SystemExit("VacationResponse/get returned no method response")
PY
}

capture_vacation_snapshot() {
  local status=0
  vacation_snapshot_file="${TMP_DIR}/vacation-snapshot.json"
  capture_vacation_response >/dev/null || status=$?
  case "${status}" in
    0) vacation_capture_done=1 ;;
    3)
      log "OOF: the JMAP session advertises no vacation-response capability; the mutation probe will be skipped"
      vacation_capture_done=0
      ;;
    *)
      echo "WARNING: could not snapshot the vacation response (status ${status}); the mutation probe will be skipped" >&2
      vacation_capture_done=0
      ;;
  esac
}

# Restore the pre-run vacation response. Returns non-zero when the snapshot
# could not be replayed: the run must FAIL rather than report success while the
# mailbox still holds the smoke reply.
restore_vacation_response_on_exit() {
  [[ "${vacation_restore_pending}" == "1" ]] || return 0
  [[ -s "${vacation_snapshot_file}" ]] || {
    echo "FAIL: the vacation restore is pending but ${vacation_snapshot_file} is missing" >&2
    return 1
  }
  log "Restoring the pre-run vacation response"
  resolve_jmap_base || return 1
  local jmap_base="${jmap_base_url}"
  local user="${STALWART_USER:-${GATEWAY_USER}}"
  local pass="${STALWART_PASS:-${GATEWAY_PASS}}"
  local attempt
  for attempt in 1 2 3; do
    rc=0
    SMOKE_JMAP_USER="${user}" SMOKE_JMAP_PASS="${pass}" \
      python3 - "${jmap_base}" "${vacation_snapshot_file}" <<'PY' || rc=$?
import base64, json, os, sys, urllib.request

jmap_base, snapshot_file = sys.argv[1:3]
cap = "urn:ietf:params:jmap:vacationresponse"
auth = base64.b64encode(
    f'{os.environ["SMOKE_JMAP_USER"]}:{os.environ["SMOKE_JMAP_PASS"]}'.encode()
).decode()

def call(session, method_calls):
    api = session["apiUrl"]
    if not api.startswith(("http://", "https://")):
        api = jmap_base.rsplit("/", 1)[0] + api
    request = urllib.request.Request(
        api,
        data=json.dumps({"using": ["urn:ietf:params:jmap:core", cap], "methodCalls": method_calls}).encode(),
        headers={"Authorization": f"Basic {auth}", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.load(response)

with urllib.request.urlopen(
    urllib.request.Request(
        f"{jmap_base}/session",
        headers={"Authorization": f"Basic {auth}"},
    ),
    timeout=30,
) as response:
    session = json.load(response)
account = session.get("primaryAccounts", {}).get(cap)
# The restore is PENDING: a session that cannot make the request must FAIL,
# or the caller would report success and delete the only snapshot.
if cap not in session.get("capabilities", {}) or not account:
    raise SystemExit("the JMAP session advertises no vacation-response capability")
snapshot = json.load(open(snapshot_file))
# RFC 8621 §8.1: an OMITTED property is left UNCHANGED, so an optional field the
# user had unset must travel as an explicit null or the smoke value survives.
for key in ("fromDate", "toDate", "subject", "textBody", "htmlBody"):
    snapshot.setdefault(key, None)

# Do NOT overwrite an edit another client made while this run was in flight.
# JMAP offers no conditional `VacationResponse/set` (no ifInState), so compare
# the CURRENT state with what this run can have left behind: the probe ENABLES
# OOF, so an OOF that is now DISABLED was turned off by someone else (or is
# already in the snapshot's state when that was disabled too). Either way the
# snapshot must not be replayed — re-enabling would clobber their change.
current = None
get_body = call(
    session,
    [["VacationResponse/get", {"accountId": account, "ids": ["singleton"]}, "g"]],
)
for name, args, call_id in get_body.get("methodResponses", []):
    if name == "error":
        raise SystemExit(f"VacationResponse/get rejected: {args}")
    if name == "VacationResponse/get" and call_id == "g":
        entries = args.get("list") or []
        if entries:
            current = entries[0]
if current is not None and not current.get("isEnabled"):
    raise SystemExit(42)
body = call(session, [["VacationResponse/set", {"accountId": account, "update": {"singleton": snapshot}}, "s"]])
answered = False
for name, args, call_id in body.get("methodResponses", []):
    if name == "error":
        raise SystemExit(f"VacationResponse/set rejected: {args}")
    if name != "VacationResponse/set" or call_id != "s":
        continue
    answered = True
    entry = args.get("notUpdated")
    if entry:
        raise SystemExit(f"VacationResponse/set failed: {entry}")
    updated = args.get("updated")
    if not updated or "singleton" not in updated:
        raise SystemExit(f"VacationResponse/set did not confirm singleton: {args}")
# A response without the matching call is NOT evidence the update ran.
if not answered:
    raise SystemExit("VacationResponse/set returned no matching method response")
PY
    # 42: the OOF state changed while the run was in flight, so the snapshot
    # must NOT be replayed over it — treat the (deliberate) skip as done.
    if [[ "${rc}" == "42" ]]; then
      log "Left the vacation response alone: another client changed the OOF state during the run"
      vacation_restore_pending=0
      if ! mark_restored "${RESTORE_MARKER_VACATION}"; then
        echo "FAIL: the vacation restore was skipped but the completion marker ${RESTORE_MARKER_VACATION} could not be written; the snapshot is kept — reconcile the mailbox by hand before any replay" >&2
        return 1
      fi
      return 0
    fi
    if [[ "${rc}" == "0" ]]; then
      vacation_restore_pending=0
      if ! mark_restored "${RESTORE_MARKER_VACATION}"; then
        echo "FAIL: the vacation response was restored but the completion marker ${RESTORE_MARKER_VACATION} could not be written; the snapshot is kept — reconcile the mailbox by hand before any replay" >&2
        return 1
      fi
      return 0
    fi
    sleep 1
  done
  echo "FAIL: could not restore the pre-run vacation response after 3 attempts; the mailbox may still hold the smoke OOF reply (snapshot kept at ${vacation_snapshot_file})" >&2
  return 1
}

restore_active_sieve_script_on_exit() {
  [[ "${sieve_restore_pending}" == "1" ]] || return 0
  if ! sieve_jmap_ready; then
    echo "FAIL: the Sieve restore is pending but STALWART_JMAP_URL is unset" >&2
    return 1
  fi
  log "Restoring the pre-run active Sieve script (${sieve_active_id:-none})"
  resolve_jmap_base || return 1
  local jmap_base="${jmap_base_url}"
  local user="${STALWART_USER:-${GATEWAY_USER}}"
  local pass="${STALWART_PASS:-${GATEWAY_PASS}}"
  local attempt
  for attempt in 1 2 3; do
    if SMOKE_JMAP_USER="${user}" SMOKE_JMAP_PASS="${pass}" \
      SMOKE_SIEVE_ACTIVE_ID="${sieve_active_id}" \
      python3 - "${jmap_base}" <<'PY'
import base64, json, os, sys, urllib.request

jmap_base = sys.argv[1]
cap = "urn:ietf:params:jmap:sieve"
auth = base64.b64encode(
    f'{os.environ["SMOKE_JMAP_USER"]}:{os.environ["SMOKE_JMAP_PASS"]}'.encode()
).decode()

def call(session, method_calls):
    api = session["apiUrl"]
    if not api.startswith(("http://", "https://")):
        api = jmap_base.rsplit("/", 1)[0] + api
    request = urllib.request.Request(
        api,
        data=json.dumps({"using": ["urn:ietf:params:jmap:core", cap], "methodCalls": method_calls}).encode(),
        headers={"Authorization": f"Basic {auth}", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.load(response)

with urllib.request.urlopen(
    urllib.request.Request(
        f"{jmap_base}/session",
        headers={"Authorization": f"Basic {auth}"},
    ),
    timeout=30,
) as response:
    session = json.load(response)
account = session.get("primaryAccounts", {}).get(cap)
# The restore is PENDING: a session that cannot make the request must FAIL.
if cap not in session.get("capabilities", {}) or not account:
    raise SystemExit("the JMAP session advertises no Sieve capability")
active = os.environ.get("SMOKE_SIEVE_ACTIVE_ID", "")
arguments = {"accountId": account}
if active:
    arguments["onSuccessActivateScript"] = active
else:
    # Stalwart extension: no script was active before the probe.
    arguments["onSuccessDeactivateScript"] = True
body = call(session, [["SieveScript/set", arguments, "s"]])
answered = False
for name, args, call_id in body.get("methodResponses", []):
    if name == "error":
        raise SystemExit(f"SieveScript/set rejected: {args}")
    if name != "SieveScript/set" or call_id != "s":
        continue
    answered = True
    for key in ("notCreated", "notUpdated", "notDestroyed"):
        entry = args.get(key)
        if entry:
            raise SystemExit(f"SieveScript/set failed ({key}): {entry}")
if not answered:
    raise SystemExit("SieveScript/set returned no matching method response")
# Stalwart can answer success without activating anything: read the state back.
body = call(session, [["SieveScript/get", {"accountId": account, "properties": ["id", "isActive"]}, "g"]])
restored = ""
answered = False
for name, args, call_id in body.get("methodResponses", []):
    if name == "error":
        raise SystemExit(f"SieveScript/get rejected: {args}")
    if name != "SieveScript/get" or call_id != "g":
        continue
    # A response for another call/account, or one without a `list`, is NOT
    # evidence that no script is active: comparing an unverified empty id with
    # an expected empty id would report a restore that never happened.
    if args.get("accountId") != account:
        raise SystemExit(f"SieveScript/get answered for account {args.get('accountId')!r}, expected {account!r}")
    if "list" not in args:
        raise SystemExit(f"SieveScript/get returned no list: {args}")
    answered = True
    for script in args["list"]:
        if script.get("isActive"):
            restored = script["id"]
if not answered:
    raise SystemExit("SieveScript/get returned no matching method response; the restore is unverified")
if restored != active:
    raise SystemExit(f"SieveScript restore read back active id {restored!r}, expected {active!r}")
PY
    then
      sieve_restore_pending=0
      if ! mark_restored "${RESTORE_MARKER_SIEVE}"; then
        echo "FAIL: the active Sieve script was restored but the completion marker ${RESTORE_MARKER_SIEVE} could not be written; the snapshot is kept — reconcile the mailbox by hand before any replay" >&2
        return 1
      fi
      return 0
    fi
    sleep 1
  done
  echo "FAIL: could not restore the pre-run active Sieve script after 3 attempts; inbox rules may be left deactivated (active id wanted: ${sieve_active_id:-none})" >&2
  return 1
}

# Close the MAPI session. Stopping the wait request does not drop the session:
# its notification sink and queue would linger until the idle TTL. Runs from the
# EXIT trap as well, so an early failure cannot leave a session behind.
mapi_cookie=""
mapi_disconnected=0
mapi_disconnect_attempts=0
# PID of the backgrounded NotificationWait curl, so the teardown can cancel it
# even when the streaming check exits early (its `--max-time` would otherwise
# keep the request alive past the failure).
mapi_wait_pid=""
mapi_disconnect() {
  if [ -n "${mapi_wait_pid}" ]; then
    kill "${mapi_wait_pid}" 2>/dev/null || true
    wait "${mapi_wait_pid}" 2>/dev/null || true
    mapi_wait_pid=""
  fi
  [ -n "${mapi_cookie}" ] || return 0
  [ "${mapi_disconnected}" = "0" ] || return 0
  # One explicit attempt plus ONE bounded retry from the EXIT handler.
  [ "${mapi_disconnect_attempts}" -lt 2 ] || return 0
  mapi_disconnect_attempts=$((mapi_disconnect_attempts + 1))
  # Marked complete only after the request SUCCEEDS: a Disconnect that never
  # reached the gateway must stay eligible for the retry.
  if curl -fsS -o /dev/null --connect-timeout 5 --max-time 15 "${auth[@]}" \
    -X POST \
    -H 'Content-Type: application/mapi-http' \
    -H 'X-RequestType: Disconnect' \
    -H 'X-RequestId: {5C3F7B2A-0000-4000-8000-000000000001}:3' \
    -H 'X-ClientInfo: {}' \
    -H "Cookie: MapiContext=${mapi_cookie}" \
    --data-binary 'MAPI' \
    "${base}/mapi/emsmdb/"; then
    mapi_disconnected=1
  fi
}

# EXIT handler: restore every mutation, and FAIL the run when a restore could
# not be completed — a mailbox left holding the smoke OOF reply, or with its
# rules script deactivated, is not a successful run. The snapshot directory is
# kept only while a restore is still pending, so the printed retry hint always
# has work to do and a completed directory is not left behind.
on_exit() {
  local status=$?
  mapi_disconnect
  cleanup_smoke_draft
  restore_oof_on_exit || status=1
  restore_vacation_response_on_exit || status=1
  restore_active_sieve_script_on_exit || status=1
  if [ "${oof_restore_pending}" = "1" ] \
    || [ "${vacation_restore_pending}" = "1" ] \
    || [ "${sieve_restore_pending}" = "1" ]; then
    echo "FAIL: the run did not complete cleanly (status ${status}); snapshots kept in ${TMP_DIR}" >&2
    echo "      Retry ONLY the restores still pending with the same GATEWAY_*/STALWART_* settings:" >&2
    echo "        SMOKE_RESTORE_DIR=$(printf '%q' "${TMP_DIR}") bash $(printf '%q' "$0")" >&2
    echo "      (a fresh run would snapshot the mailbox again, not replay these)" >&2
  else
    if [ "${status}" -ne 0 ]; then
      echo "FAIL: the run did not complete cleanly (status ${status}); all restores completed, scratch directory removed" >&2
    fi
    remove_smoke_dir
  fi
  exit "${status}"
}

# A draft this run created but may not have sent. `smoke_draft_id` is set the
# moment CreateItem answers, so a failure before SendItem completes still names
# the item to remove; `smoke_draft_rejected=1` means SendItem answered a
# definite operation error (the item is still a draft and may be deleted). An
# UNCERTAIN outcome (transport failure, 5xx, unparsable response) may have
# committed the send, so the id is only REPORTED — deleting it could destroy
# the Sent copy.
smoke_draft_id=""
smoke_draft_change_key=""
smoke_draft_rejected=0

cleanup_smoke_draft() {
  [[ -n "${smoke_draft_id}" ]] || return 0
  if [[ "${smoke_draft_rejected}" != "1" ]]; then
    echo "WARNING: the smoke draft ${smoke_draft_id} may or may not have been sent; it is left in place — verify the mailbox by hand" >&2
    return 0
  fi
  log "Deleting the unsent smoke draft ${smoke_draft_id}"
  if request_xml \
    "${base}/EWS/Exchange.asmx" \
    "${TMP_DIR}/delete-draft.xml" \
    "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><m:DeleteItem xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\" DeleteType=\"HardDelete\"><m:ItemIds><t:ItemId Id=\"${smoke_draft_id}\" ChangeKey=\"${smoke_draft_change_key}\"/></m:ItemIds></m:DeleteItem></s:Body></s:Envelope>"; then
    if grep -q 'ResponseCode>ErrorItemNotFound' "${TMP_DIR}/delete-draft.xml"; then
      log "The smoke draft was already gone (the send committed); nothing to delete"
    elif grep -q 'ResponseCode>NoError' "${TMP_DIR}/delete-draft.xml"; then
      log "Deleted the unsent smoke draft"
    else
      echo "WARNING: could not delete the unsent smoke draft ${smoke_draft_id}; remove it by hand" >&2
    fi
  else
    echo "WARNING: could not delete the unsent smoke draft ${smoke_draft_id}; remove it by hand" >&2
  fi
  return 0
}

# The EXIT trap references `auth`/`base`, so it is installed only once both are
# bound (`set -u` would otherwise abort the trap on an early failure).
trap 'on_exit' EXIT

if [[ -z "${restore_dir}" ]]; then
  # Record what this directory snapshots BEFORE any probe runs, so a later
  # restore-only invocation can prove the directory belongs to this mailbox.
  SMOKE_JMAP_ACCOUNT_ID="$(current_jmap_account_id || true)"
  write_smoke_manifest || {
    echo "FAIL: could not write the smoke manifest ${SMOKE_MANIFEST}" >&2
    exit 2
  }
fi

created_item_id=""
created_change_key=""

check_dns_dual_stack() {
  local host="$1"
  local a_record=""
  local aaaa_record=""
  if command -v getent >/dev/null 2>&1; then
    a_record="$(getent ahostsv4 "$host" | awk 'NR==1{print $1}')"
    aaaa_record="$(getent ahostsv6 "$host" | awk 'NR==1{print $1}')"
  fi
  if [[ -z "$a_record" || -z "$aaaa_record" ]]; then
    log "Warning: could not verify both A and AAAA via local resolver for ${host}."
  else
    log "Dual-stack DNS verified for ${host}: A=${a_record} AAAA=${aaaa_record}"
  fi
}

log() {
  printf '[smoke] %s\n' "$*"
}

# ---- smoke-run manifest --------------------------------------------------
# The scratch directory holds snapshots of REAL mailbox state, so it may only
# ever be replayed or deleted when it is provably one of OUR directories. The
# manifest records the targets the snapshots were taken from; restore-only
# refuses a directory whose manifest is missing (an operator's `tests` dir) or
# names a DIFFERENT mailbox (Alice's directory with Bob's credentials exported
# must not write Bob's mailbox and then delete Alice's recovery data).
SMOKE_MANIFEST="${TMP_DIR}/smoke-manifest.json"
SMOKE_JMAP_ACCOUNT_ID=""

write_smoke_manifest() {
  SMOKE_GATEWAY_BASE="${GATEWAY_BASE_URL}" \
  SMOKE_GATEWAY_USER="${GATEWAY_USER}" \
  SMOKE_BACKEND_URL="${STALWART_JMAP_URL:-}" \
  SMOKE_BACKEND_USER="${STALWART_USER:-}" \
  SMOKE_ACCOUNT_ID="${SMOKE_JMAP_ACCOUNT_ID}" \
  python3 - "${SMOKE_MANIFEST}" <<'PY'
import json, os, sys
json.dump(
    {
        "tool": "outlook_cloudflare_smoke",
        "gateway_base": os.environ.get("SMOKE_GATEWAY_BASE", ""),
        "gateway_user": os.environ.get("SMOKE_GATEWAY_USER", ""),
        "backend_url": os.environ.get("SMOKE_BACKEND_URL", ""),
        "backend_user": os.environ.get("SMOKE_BACKEND_USER", ""),
        "jmap_account": os.environ.get("SMOKE_ACCOUNT_ID", ""),
    },
    open(sys.argv[1], "w"),
)
PY
}

# One manifest field, or an empty string. Fails when the file is not a smoke
# manifest, so an unrelated directory can never be mistaken for one.
manifest_get() {
  python3 - "${SMOKE_MANIFEST}" "$1" <<'PY'
import json, sys
try:
    doc = json.load(open(sys.argv[1]))
except Exception:
    sys.exit(1)
if doc.get("tool") != "outlook_cloudflare_smoke":
    sys.exit(1)
print(doc.get(sys.argv[2], ""))
PY
}

# The JMAP account the CURRENT credentials resolve to (the mailbox a replay
# would write), or empty when the session cannot be read.
current_jmap_account_id() {
  sieve_jmap_ready || return 0
  resolve_jmap_base || return 0
  local jmap_base="${jmap_base_url}"
  local user="${STALWART_USER:-${GATEWAY_USER}}"
  local pass="${STALWART_PASS:-${GATEWAY_PASS}}"
  curl -fsS -u "${user}:${pass}" "${CURL_DEADLINE[@]}" \
    "${jmap_base}/session" >"${TMP_DIR}/account-session.json" 2>/dev/null || return 0
  python3 - "${TMP_DIR}/account-session.json" <<'PY'
import json, sys
session = json.load(open(sys.argv[1]))
accounts = session.get("primaryAccounts", {})
for cap in (
    "urn:ietf:params:jmap:vacationresponse",
    "urn:ietf:params:jmap:sieve",
    "urn:ietf:params:jmap:mail",
):
    if accounts.get(cap):
        print(accounts[cap])
        raise SystemExit(0)
PY
}

# Remove ONLY the artifacts this script creates, then the directory itself with
# `rmdir`. A directory without our manifest is never touched, and unrelated
# files an operator keeps next to a snapshot make `rmdir` fail harmlessly
# instead of being deleted.
remove_smoke_dir() {
  if [[ ! -f "${SMOKE_MANIFEST}" ]]; then
    echo "WARNING: ${TMP_DIR} holds no smoke manifest; leaving it in place" >&2
    return 0
  fi
  local f
  for f in "${TMP_DIR}"/* "${TMP_DIR}"/.[!.]*; do
    [[ -e "${f}" ]] || continue
    [[ -f "${f}" ]] && rm -f "${f}"
  done
  rmdir "${TMP_DIR}" 2>/dev/null || echo "WARNING: ${TMP_DIR} still holds files the smoke run did not create; leaving it in place" >&2
}

# Restore-only mode: rebuild the snapshot state from the kept directory and
# replay ONLY the restores that are still pending (a marker is written when a
# restore succeeds). Everything below needs `auth`/`base`, so it runs after
# they are bound and before the EXIT trap is installed (the trap must not
# replay twice).
if [[ -n "${SMOKE_RESTORE_DIR:-}" ]]; then
  # This block IS the restore, and it reports its own outcome: disarm the EXIT
  # trap (installed above) so it cannot replay the same snapshots again.
  trap - EXIT
  # A directory is only ours when its manifest says so; anything else (a typo
  # pointing at `tests`) must be left completely untouched.
  if ! manifest_get tool >/dev/null 2>&1; then
    echo "FAIL: ${TMP_DIR} is not a smoke snapshot directory (no readable ${SMOKE_MANIFEST}); refusing to replay or delete it." >&2
    exit 2
  fi
  want_base="$(manifest_get gateway_base || true)"
  want_user="$(manifest_get gateway_user || true)"
  want_backend_user="$(manifest_get backend_user || true)"
  want_account="$(manifest_get jmap_account || true)"
  if [ "${want_base}" != "${GATEWAY_BASE_URL}" ] || [ "${want_user}" != "${GATEWAY_USER}" ]; then
    echo "FAIL: ${TMP_DIR} holds snapshots for ${want_user}@${want_base}, but this run targets ${GATEWAY_USER}@${GATEWAY_BASE_URL}." >&2
    echo "      Refusing to replay another mailbox's snapshot (export that mailbox's credentials instead)." >&2
    exit 2
  fi
  if [ -n "${want_backend_user}" ] && [ -n "${STALWART_USER:-}" ] \
    && [ "${want_backend_user}" != "${STALWART_USER}" ]; then
    echo "FAIL: ${TMP_DIR} holds snapshots taken against backend user ${want_backend_user}, but STALWART_USER is ${STALWART_USER}." >&2
    exit 2
  fi
  # The password may legitimately have rotated, so the ACCOUNT is compared, not
  # the credentials: a different resolved account means the replay would write
  # a mailbox the snapshots never described.
  if [ -n "${want_account}" ]; then
    got_account="$(current_jmap_account_id || true)"
    if [ -n "${got_account}" ] && [ "${got_account}" != "${want_account}" ]; then
      echo "FAIL: the snapshots were taken against JMAP account ${want_account}, but the current credentials resolve to ${got_account}." >&2
      exit 2
    fi
  fi
  log "Restore-only mode: replaying the pending restores in ${TMP_DIR}"
  if [[ -s "${TMP_DIR}/oof-original.xml" && ! -f "${RESTORE_MARKER_OOF}" ]]; then
    oof_restore_payload="$(oof_payload_from_response_file "${TMP_DIR}/oof-original.xml")"
    if [[ -n "${oof_restore_payload}" ]]; then
      oof_restore_pending=1
    fi
  fi
  if [[ -s "${TMP_DIR}/vacation-snapshot.json" && ! -f "${RESTORE_MARKER_VACATION}" ]]; then
    vacation_snapshot_file="${TMP_DIR}/vacation-snapshot.json"
    vacation_restore_pending=1
  fi
  if [[ -f "${TMP_DIR}/sieve-active.txt" && ! -f "${RESTORE_MARKER_SIEVE}" ]]; then
    sieve_active_id="$(cat "${TMP_DIR}/sieve-active.txt")"
    sieve_restore_pending=1
  fi
  if [ "${oof_restore_pending}" != "1" ] \
    && [ "${vacation_restore_pending}" != "1" ] \
    && [ "${sieve_restore_pending}" != "1" ]; then
    log "Restore-only mode: every snapshot was already restored; removing ${TMP_DIR}"
    remove_smoke_dir
    exit 0
  fi
  rc=0
  restore_oof_on_exit || rc=1
  restore_vacation_response_on_exit || rc=1
  restore_active_sieve_script_on_exit || rc=1
  if [ "${oof_restore_pending}" = "1" ] \
    || [ "${vacation_restore_pending}" = "1" ] \
    || [ "${sieve_restore_pending}" = "1" ]; then
    rc=1
  fi
  if [ "${rc}" -eq 0 ]; then
    remove_smoke_dir
    log "Restore complete; the snapshot directory was removed"
  else
    echo "FAIL: the restore did not complete; snapshots kept in ${TMP_DIR}" >&2
  fi
  exit "${rc}"
fi

require_contains() {
  local file="$1"
  local needle="$2"
  if ! grep -q "$needle" "$file"; then
    echo "Expected '$needle' in $file" >&2
    cat "$file" >&2
    exit 1
  fi
}

# Assert an EAS response carries a specific `<Section><Status>N</Status>`
# (whitespace-tolerant) instead of a bare `<Status>1</Status>` that could
# belong to any other section of the same document.
require_eas_status() {
  local file="$1"
  local section="$2"
  local want="$3"
  python3 - "$file" "$section" "$want" <<'PY'
import re
import sys

data = open(sys.argv[1]).read()
pattern = r"<%s>\s*<Status>(\d+)</Status>" % re.escape(sys.argv[2])
match = re.search(pattern, data)
if not match:
    sys.exit(f"no <{sys.argv[2]}><Status> in {sys.argv[1]}")
if match.group(1) != sys.argv[3]:
    sys.exit(
        f"<{sys.argv[2]}> reported Status {match.group(1)}, expected {sys.argv[3]}"
    )
PY
}

extract_item_id_and_change_key() {
  python3 - "$1" <<'PY'
import sys
import xml.etree.ElementTree as ET

root = ET.parse(sys.argv[1]).getroot()
for elem in root.iter():
    if elem.tag.endswith("ItemId"):
        item_id = elem.attrib.get("Id")
        change_key = elem.attrib.get("ChangeKey")
        if item_id and change_key:
            print(item_id)
            print(change_key)
            raise SystemExit(0)
raise SystemExit(1)
PY
}

request_xml() {
  local url="$1"
  local outfile="$2"
  local data="$3"
  shift 3 || true
  curl -fsS "${CURL_DEADLINE[@]}" "${auth[@]}" \
    -H 'Content-Type: text/xml; charset=utf-8' \
    "$@" \
    --data "$data" \
    "$url" >"$outfile"
}


if [[ "${base}" =~ ^https?://([^/:]+) ]]; then
  check_dns_dual_stack "${BASH_REMATCH[1]}"
fi

# Android's account wizard probes autodiscover.<mail-domain> first. Verify the
# host actually resolves so a missing DNS record is reported here (with a clear
# message) rather than as an opaque TLS/connection error inside the wizard.
if [[ "${base}" =~ ^https?://([^/:]+) && "${BASH_REMATCH[1]}" == *.* ]]; then
  host="${BASH_REMATCH[1]}"
  domain="${host#*.}"
  if command -v getent >/dev/null 2>&1; then
    if getent hosts "autodiscover.${domain}" >/dev/null 2>&1; then
      log "Autodiscover DNS record resolves: autodiscover.${domain}"
    else
      log "Warning: autodiscover.${domain} did not resolve; Android's Exchange-account wizard may fail."
    fi
  fi
fi

log "Checking ActiveSync OPTIONS"
curl -fsSI "${auth[@]}" "${base}/Microsoft-Server-ActiveSync" >"${TMP_DIR}/options.txt"
require_contains "${TMP_DIR}/options.txt" "MS-ASProtocolVersions"

log "Checking ActiveSync 401 Bearer header (AutoDetect compatibility)"
# Unauthenticated request should return 401 with both Bearer and Basic.
# Per MS-XOAUTH §4.1, the Bearer header must include authorization_uri —
# without it, AutoDetect reports "missing authorization URL" and falls back to IMAP.
curl -sSI "${base}/Microsoft-Server-ActiveSync" >"${TMP_DIR}/eas-401.txt"
require_contains "${TMP_DIR}/eas-401.txt" "WWW-Authenticate: Bearer"
require_contains "${TMP_DIR}/eas-401.txt" "authorization_uri"
require_contains "${TMP_DIR}/eas-401.txt" "trusted_issuers"
require_contains "${TMP_DIR}/eas-401.txt" "WWW-Authenticate: Basic"

log "Checking Autodiscover XML"
curl -fsS \
  -H 'Content-Type: text/xml; charset=utf-8' \
  --data "<?xml version=\"1.0\"?><Autodiscover xmlns=\"http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006\"><Request><EMailAddress>${GATEWAY_USER}</EMailAddress><AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</AcceptableResponseSchema></Request></Autodiscover>" \
  "${base}/autodiscover/autodiscover.xml" >"${TMP_DIR}/autodiscover.xml"
require_contains "${TMP_DIR}/autodiscover.xml" "<EwsUrl>${base}/EWS/Exchange.asmx</EwsUrl>"
require_contains "${TMP_DIR}/autodiscover.xml" "<ASUrl>${base}/Microsoft-Server-ActiveSync</ASUrl>"

log "Checking Autodiscover SOAP"
curl -fsS \
  -H 'Content-Type: application/soap+xml; charset=utf-8' \
  --data "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" xmlns:a=\"http://schemas.microsoft.com/exchange/2010/Autodiscover\"><s:Body><a:GetUserSettingsRequestMessage><a:Request><a:Users><a:User><a:Mailbox>${GATEWAY_USER}</a:Mailbox></a:User></a:Users><a:RequestedSettings><a:Setting>ExternalEwsUrl</a:Setting><a:Setting>MobileSyncServer</a:Setting></a:RequestedSettings></a:Request></a:GetUserSettingsRequestMessage></s:Body></s:Envelope>" \
  "${base}/autodiscover/autodiscover.svc" >"${TMP_DIR}/autodiscover.soap.xml"
require_contains "${TMP_DIR}/autodiscover.soap.xml" "ExternalEwsUrl"
require_contains "${TMP_DIR}/autodiscover.soap.xml" "MobileSyncServer"

log "Checking Autodiscover JSON (Protocol=ActiveSync, as requested by Outlook Android)"
curl -fsS "${base}/autodiscover/autodiscover.json?Protocol=ActiveSync" >"${TMP_DIR}/autodiscover.json"
require_contains "${TMP_DIR}/autodiscover.json" "\"Protocol\":\"ActiveSync\""
require_contains "${TMP_DIR}/autodiscover.json" "\"Url\":\"${base}/Microsoft-Server-ActiveSync\""

log "Checking Autodiscover JSON v1.0 path form with explicit email"
curl -fsS "${base}/autodiscover/autodiscover.json/v1.0/${GATEWAY_USER}?Protocol=ActiveSync" >"${TMP_DIR}/autodiscover.v1path.json"
require_contains "${TMP_DIR}/autodiscover.v1path.json" "\"Protocol\":\"ActiveSync\""
require_contains "${TMP_DIR}/autodiscover.v1path.json" "\"Url\":\"${base}/Microsoft-Server-ActiveSync\""

log "Checking Autodiscover JSON rejects missing/unknown Protocol (real Exchange V2 behaviour)"
status="$(curl -sS -o "${TMP_DIR}/autodiscover-missing.json" -w "${HTTP_CODE_FMT}" "${base}/autodiscover/autodiscover.json")"
[ "${status}" = "400" ] || { echo "FAIL: missing Protocol returned HTTP ${status}, expected 400" >&2; exit 1; }
require_contains "${TMP_DIR}/autodiscover-missing.json" "\"code\":\"MissingProtocol\""
status="$(curl -sS -o "${TMP_DIR}/autodiscover-unknown.json" -w "${HTTP_CODE_FMT}" "${base}/autodiscover/autodiscover.json?Protocol=Substrate")"
[ "${status}" = "400" ] || { echo "FAIL: unknown Protocol returned HTTP ${status}, expected 400" >&2; exit 1; }
require_contains "${TMP_DIR}/autodiscover-unknown.json" "\"code\":\"InvalidProtocol\""
status="$(curl -sS -o "${TMP_DIR}/autodiscover-rest.json" -w "${HTTP_CODE_FMT}" "${base}/autodiscover/autodiscover.json?Protocol=Rest")"
[ "${status}" = "400" ] || { echo "FAIL: Rest Protocol returned HTTP ${status}, expected 400 (no REST endpoint)" >&2; exit 1; }

log "Checking Autodiscover XML mobilesync schema (Outlook Android Exchange-account flow)"
curl -fsS \
  -H 'Content-Type: text/xml; charset=utf-8' \
  --data "<?xml version=\"1.0\"?><Autodiscover xmlns=\"http://schemas.microsoft.com/exchange/autodiscover/mobilesync/requestschema/2006\"><Request><EMailAddress>${GATEWAY_USER}</EMailAddress><AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006</AcceptableResponseSchema></Request></Autodiscover>" \
  "${base}/autodiscover/autodiscover.xml" >"${TMP_DIR}/autodiscover-mobilesync.xml"
require_contains "${TMP_DIR}/autodiscover-mobilesync.xml" "mobilesync/responseschema/2006"
require_contains "${TMP_DIR}/autodiscover-mobilesync.xml" "<Url>${base}/Microsoft-Server-ActiveSync</Url>"
require_contains "${TMP_DIR}/autodiscover-mobilesync.xml" "<Type>MobileSync</Type>"

log "Checking ActiveSync FolderSync bootstrap"
curl -fsS "${CURL_DEADLINE[@]}" "${auth[@]}" \
  -H 'Content-Type: application/xml; charset=utf-8' \
  --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><FolderSync xmlns=\"FolderHierarchy:\"><SyncKey>0</SyncKey></FolderSync>" \
  "${base}/Microsoft-Server-ActiveSync?Cmd=FolderSync&User=${GATEWAY_USER}&DeviceId=smoke-device&DeviceType=Outlook" >"${TMP_DIR}/foldersync.xml"
require_contains "${TMP_DIR}/foldersync.xml" "${EAS_STATUS_OK}"
require_contains "${TMP_DIR}/foldersync.xml" "<DisplayName>Calendar</DisplayName>"

log "Checking ActiveSync invalid SyncKey handling"
curl -fsS "${CURL_DEADLINE[@]}" "${auth[@]}" \
  -H 'Content-Type: application/xml; charset=utf-8' \
  --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><Sync xmlns=\"AirSync:\"><Collections><Collection><Class>Calendar</Class><SyncKey>bogus</SyncKey><CollectionId>1</CollectionId></Collection></Collections></Sync>" \
  "${base}/Microsoft-Server-ActiveSync?Cmd=Sync&User=${GATEWAY_USER}&DeviceId=smoke-device&DeviceType=Outlook" >"${TMP_DIR}/sync-invalid.xml"
# [MS-ASCMD] §2.2.3.177.17: Sync collection status 3 = invalid
# synchronization key (FolderSync keeps 9).
require_contains "${TMP_DIR}/sync-invalid.xml" "<Status>3</Status>"

# ---------------------------------------------------------------------------
# Audit item 9: S/MIME certificates in the GAL (MS-ASCMD ResolveRecipients).
# ---------------------------------------------------------------------------
log "Checking EAS ResolveRecipients without CertificateRetrieval emits no Certificates block"
curl -fsS "${CURL_DEADLINE[@]}" "${auth[@]}" \
  -H 'Content-Type: application/xml; charset=utf-8' \
  --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><ResolveRecipients xmlns=\"ResolveRecipients:\"><To>${GATEWAY_USER}</To></ResolveRecipients>" \
  "${base}/Microsoft-Server-ActiveSync?Cmd=ResolveRecipients&User=${GATEWAY_USER}&DeviceId=smoke-device&DeviceType=Outlook" >"${TMP_DIR}/rr-nocert.xml"
require_contains "${TMP_DIR}/rr-nocert.xml" "${EAS_STATUS_OK}"
require_contains "${TMP_DIR}/rr-nocert.xml" "<EmailAddress>"

log "Checking EAS ResolveRecipients with CertificateRetrieval=2 (S/MIME GAL certificates)"
curl -fsS "${CURL_DEADLINE[@]}" "${auth[@]}" \
  -H 'Content-Type: application/xml; charset=utf-8' \
  --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><ResolveRecipients xmlns=\"ResolveRecipients:\"><To>${GATEWAY_USER}</To><Options><CertificateRetrieval>2</CertificateRetrieval></Options></ResolveRecipients>" \
  "${base}/Microsoft-Server-ActiveSync?Cmd=ResolveRecipients&User=${GATEWAY_USER}&DeviceId=smoke-device&DeviceType=Outlook" >"${TMP_DIR}/rr-cert.xml"
require_contains "${TMP_DIR}/rr-cert.xml" "${EAS_STATUS_OK}"
require_contains "${TMP_DIR}/rr-cert.xml" "<Certificates>"

log "Checking EAS ResolveRecipients rejects invalid CertificateRetrieval (MS-ASCMD Status 5)"
curl -fsS "${CURL_DEADLINE[@]}" "${auth[@]}" \
  -H 'Content-Type: application/xml; charset=utf-8' \
  --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><ResolveRecipients xmlns=\"ResolveRecipients:\"><To>${GATEWAY_USER}</To><Options><CertificateRetrieval>9</CertificateRetrieval></Options></ResolveRecipients>" \
  "${base}/Microsoft-Server-ActiveSync?Cmd=ResolveRecipients&User=${GATEWAY_USER}&DeviceId=smoke-device&DeviceType=Outlook" >"${TMP_DIR}/rr-badopt.xml"
require_contains "${TMP_DIR}/rr-badopt.xml" "<Status>5</Status>"

log "Checking EAS ResolveRecipients WBXML wire format carries certificates (real Outlook Android form)"
python3 - "$TMP_DIR" <<'PY'
"""Encode a ResolveRecipients request in WBXML and POST it to the EAS
endpoint, then assert the WBXML response contains the code-page-10
Certificates/Status tokens."""
import os, sys

user = os.environ["GATEWAY_USER"]

def str_i(s: bytes) -> bytes:
    return b"\x03" + s + b"\x00"

# Code page 10 (ResolveRecipients) tags per MS-ASWBXML.
def t(code: int, content: bytes = b"") -> bytes:
    if content:
        return bytes([0x40 | code]) + content + b"\x01"
    return bytes([0x40 | code, 0x01])

wbxml = (
    b"\x03\x01\x6a\x00"             # header: WBXML 1.3, UTF-8, str table len 0
    b"\x00\x0a"                     # SWITCH_PAGE 10 (ResolveRecipients)
    + t(0x05,                       # ResolveRecipients
        t(0x10, str_i(user.encode())) # To = the configured mailbox user
        + t(0x0F,                   # Options
            t(0x11, str_i(b"2"))    # CertificateRetrieval = 2 (full certs)
        )
    )
)

import urllib.request
req = urllib.request.Request(
    __import__("os").environ["GATEWAY_BASE_URL"].rstrip("/")
    + "/Microsoft-Server-ActiveSync?Cmd=ResolveRecipients&User="
    + __import__("os").environ["GATEWAY_USER"]
    + "&DeviceId=smoke-device&DeviceType=Outlook",
    data=wbxml,
    method="POST",
)
import base64
cred = base64.b64encode(
    (__import__("os").environ["GATEWAY_USER"] + ":" + __import__("os").environ["GATEWAY_PASS"]).encode()
).decode()
req.add_header("Authorization", "Basic " + cred)
req.add_header("Content-Type", "application/vnd.ms-sync")
req.add_header("MS-ASProtocolVersion", "16.1")
with urllib.request.urlopen(req) as resp:
    body = resp.read()

if body[:4] != b"\x03\x01\x6a\x00":
    raise SystemExit("FAIL: ResolveRecipients response is not WBXML")

# Walk the token stream tracking SWITCH_PAGE and skipping STR_I bodies, so
# certificates are confirmed as real code-page-10 element tokens and not as
# byte values inside inline strings (e.g. base64 certificate data).
tags = []           # (code_page, token) pairs of element-open tokens
cp = 0
i = 4
while i < len(body):
    b = body[i]
    if b == 0x00:  # SWITCH_PAGE
        cp = body[i + 1]
        i += 2
        continue
    if b == 0x03:  # STR_I
        end = body.index(0, i + 1)
        i = end + 1
        continue
    if b == 0xC3:  # OPAQUE: u32 length + data
        n = int.from_bytes(body[i + 1 : i + 5], "big")
        i = i + 5 + n
        continue
    if b == 0x01:  # END
        i += 1
        continue
    tags.append((cp, b & 0x3F))
    i += 1

if not tags or tags[0] != (10, 0x05):
    raise SystemExit(f"FAIL: first element must be ResolveRecipients on code page 10: {tags[:4]}")
if (10, 0x0C) not in tags:
    raise SystemExit(f"FAIL: Certificates element (cp10/0x0C) missing; tokens: {tags}")
print("[smoke] WBXML ResolveRecipients response carries Certificates on code page 10")
PY

log "Checking EWS GetFolder"
request_xml \
  "${base}/EWS/Exchange.asmx" \
  "${TMP_DIR}/getfolder.xml" \
  "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><m:GetFolder xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\"><m:FolderShape><t:BaseShape>Default</t:BaseShape></m:FolderShape><m:FolderIds><t:DistinguishedFolderId Id=\"calendar\"/></m:FolderIds></m:GetFolder></s:Body></s:Envelope>"
require_contains "${TMP_DIR}/getfolder.xml" "CalendarFolder"

log "Checking EWS GetUserAvailability"
request_xml \
  "${base}/EWS/Exchange.asmx" \
  "${TMP_DIR}/availability.xml" \
  "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><m:GetUserAvailabilityRequest xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\"><t:TimeZone><t:Bias>0</t:Bias><t:StandardTime><t:Bias>0</t:Bias><t:Time>02:00:00</t:Time><t:DayOrder>1</t:DayOrder><t:Month>11</t:Month><t:DayOfWeek>Sunday</t:DayOfWeek></t:StandardTime><t:DaylightTime><t:Bias>-60</t:Bias><t:Time>02:00:00</t:Time><t:DayOrder>2</t:DayOrder><t:Month>3</t:Month><t:DayOfWeek>Sunday</t:DayOfWeek></t:DaylightTime></t:TimeZone><m:MailboxDataArray><t:MailboxData><t:Email><t:Address>${GATEWAY_USER}</t:Address></t:Email><t:AttendeeType>Required</t:AttendeeType><t:ExcludeConflicts>false</t:ExcludeConflicts></t:MailboxData></m:MailboxDataArray><t:FreeBusyViewOptions><t:TimeWindow><t:StartTime>2026-03-22T00:00:00Z</t:StartTime><t:EndTime>2026-03-29T00:00:00Z</t:EndTime></t:TimeWindow><t:MergedFreeBusyIntervalInMinutes>30</t:MergedFreeBusyIntervalInMinutes><t:RequestedView>DetailedMerged</t:RequestedView></t:FreeBusyViewOptions></m:GetUserAvailabilityRequest></s:Body></s:Envelope>"
require_contains "${TMP_DIR}/availability.xml" "MergedFreeBusy"
require_contains "${TMP_DIR}/availability.xml" "CalendarEventArray"

# The mutation probe changes REAL mailbox state, so it runs only when BOTH
# snapshots needed to undo it are available: the active Sieve script (Stalwart
# deactivates it when OOF is enabled) and the complete vacation response (the
# EAS Get does not expose subject/htmlBody/fromDate/toDate, so replaying it
# alone would leave the smoke reply text behind). Otherwise the run stays
# read-only. This gate sits BEFORE the first write, so a run without the
# snapshots never mutates anything.
if [[ "${RUN_MUTATION_PROBE:-0}" == "1" ]]; then
  # The snapshots protect the mailbox the EAS probes write to (GATEWAY_USER).
  # Snapshotting a DIFFERENT mailbox would restore the wrong one, so the probe
  # refuses to run in that configuration.
  if [[ -n "${STALWART_USER:-}" && "${STALWART_USER,,}" != "${GATEWAY_USER,,}" ]]; then
    log "SKIP: STALWART_USER (${STALWART_USER}) differs from GATEWAY_USER (${GATEWAY_USER});"
    log "      the snapshots would describe another mailbox than the probes mutate."
    log "      Set STALWART_USER=${GATEWAY_USER} to run the mutation probe."
    RUN_MUTATION_PROBE=0
  fi
fi
if [[ "${RUN_MUTATION_PROBE:-0}" == "1" ]]; then
  capture_sieve_snapshot
  capture_vacation_snapshot
  if [[ "${sieve_snapshot_ok}" != "1" || "${vacation_capture_done}" != "1" ]]; then
    log "SKIP: the mutation probe needs the Sieve-script AND vacation-response snapshots to undo itself."
    log "      Set STALWART_JMAP_URL (plus STALWART_USER/STALWART_PASS when they differ) so both can be"
    log "      captured; this run continues with the read-only probes only."
    RUN_MUTATION_PROBE=0
  fi
fi

# ---------------------------------------------------------------------------
# Audit item 5: verify JMAP Calendars against Stalwart v1.1.0 at deploy time.
#
# When STALWART_JMAP_URL is set (e.g. http://stalwart:8080/jmap), this checks
# the backend directly — the capability the gateway itself validates at
# startup via GATEWAY_CALENDAR_CAPABILITY_CHECK. The real CalendarEvent/set
# write round-trip (a recurring event plus a per-instance exception, the shape
# EAS MS-ASCAL <Exceptions> relies on, destroyed afterwards) is a WRITE and so
# sits under the RUN_MUTATION_PROBE gate with every other mutation.
# ---------------------------------------------------------------------------
if [[ -n "${STALWART_JMAP_URL:-}" ]]; then
  log "Checking Stalwart JMAP session advertises urn:ietf:params:jmap:calendars"
  stalwart_auth=(-u "${STALWART_USER:-${GATEWAY_USER}}:${STALWART_PASS:-${GATEWAY_PASS}}")
  resolve_jmap_base || {
    echo "FAIL: STALWART_JMAP_URL=${STALWART_JMAP_URL} did not answer /session (with or without /jmap)" >&2
    exit 1
  }
  jmap_base="${jmap_base_url}"
  curl -fsS "${stalwart_auth[@]}" "${jmap_base}/session" >"${TMP_DIR}/jmap-session.json"
  require_contains "${TMP_DIR}/jmap-session.json" '"urn:ietf:params:jmap:calendars"'
fi

# The round-trip below WRITES a temporary event (destroyed in its `finally`
# block, but a hard kill would leave it behind), so it needs the mutation gate.
if [[ "${RUN_MUTATION_PROBE:-0}" == "1" && -n "${STALWART_JMAP_URL:-}" ]]; then
  jmap_base="${jmap_base_url}"
  log "Running CalendarEvent/set recurring+exception round-trip against Stalwart"
  # Credentials go via the environment, never the argument vector: argv is
  # world-readable through ps and /proc/<pid>/cmdline (CWE-214).
  SMOKE_JMAP_USER="${STALWART_USER:-${GATEWAY_USER}}" \
  SMOKE_JMAP_PASS="${STALWART_PASS:-${GATEWAY_PASS}}" \
  python3 - "$jmap_base" "${TMP_DIR}/jmap-session.json" <<'PY'
import base64, json, os, sys, urllib.request

jmap_base, session_file = sys.argv[1:3]
user = os.environ["SMOKE_JMAP_USER"]
password = os.environ["SMOKE_JMAP_PASS"]
session = json.load(open(session_file))
cap = "urn:ietf:params:jmap:calendars"
account = session["primaryAccounts"][cap]
api_url = session["apiUrl"]
if api_url.startswith("http://") or api_url.startswith("https://"):
    pass
else:
    api_url = jmap_base.rsplit("/", 1)[0] + api_url
auth = base64.b64encode(f"{user}:{password}".encode()).decode()

def call(using, method_calls):
    req = urllib.request.Request(
        api_url,
        data=json.dumps({"using": using, "methodCalls": method_calls}).encode(),
        headers={"Authorization": f"Basic {auth}", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req) as resp:
        return json.load(resp)

# Find any calendar in the account.
resp = call(["urn:ietf:params:jmap:core", cap],
            [["Calendar/get", {"accountId": account, "ids": None}, "g"]])
cal_list = resp["methodResponses"][0][1]["list"]
if not cal_list:
    raise SystemExit("no calendars returned by Calendar/get")
calendar_id = cal_list[0]["id"]

# Create a weekly recurring event with one excluded instance (exception).
# Verified live against stalwartlabs/stalwart:v1.1.0: RFC-form
# `recurrenceRules` arrays are rejected; this build speaks the older-draft
# spelling `recurrenceRule` (single object) + `recurrenceOverrides`.
# Unique UID per run: Stalwart rejects a create whose UID collides with an
# event orphaned by an earlier failed cleanup, which would break re-runs.
import uuid
uid = f"jmap-cal-smoke-event-{uuid.uuid4()}"
create = {
    "accountId": account,
    "create": {
        "ev1": {
            "calendarIds": {calendar_id: True},
            "uid": uid,
            "title": "jmap-cal-smoke recurring",
            "start": "2026-03-02T09:00:00",
            "timeZone": "Europe/Berlin",
            "duration": "PT1H",
            "recurrenceRule": {"frequency": "weekly"},
            "recurrenceOverrides": {
                "2026-03-09T09:00:00": {"excluded": True}
            },
        }
    },
}
resp = call(["urn:ietf:params:jmap:core", cap], [["CalendarEvent/set", create, "s"]])
args = resp["methodResponses"][0][1]
# notCreated only signals failure when non-null and non-empty; servers may
# echo an explicit null or empty object on success.
nc = args.get("notCreated")
if nc is not None and (not isinstance(nc, dict) or nc):
    raise SystemExit(f"CalendarEvent/set create failed: {nc}")
event_id = args["created"]["ev1"]["id"]

try:
    # Read back and assert the recurrence and exception survive.
    resp = call(
        ["urn:ietf:params:jmap:core", cap],
        [["CalendarEvent/get",
          {"accountId": account, "ids": [event_id],
           "properties": ["uid", "recurrenceRule", "recurrenceOverrides", "timeZone"]},
          "r"]],
    )
    ev = resp["methodResponses"][0][1]["list"][0]
    assert ev["recurrenceRule"]["frequency"] == "weekly", ev
    assert ev["recurrenceOverrides"]["2026-03-09T09:00:00"]["excluded"] is True, ev
    # The event must expand into its first occurrence window.
    resp = call(
        ["urn:ietf:params:jmap:core", cap],
        [["CalendarEvent/query",
          {"accountId": account,
           "filter": {"after": "2026-03-02T00:00:00Z",
                      "before": "2026-03-03T00:00:00Z"}},
          "q"]],
    )
    ids = resp["methodResponses"][0][1].get("ids", [])
    assert event_id in ids, ids
    print("[smoke] recurrence + exception round-trip + occurrence expansion OK")
finally:
    call(["urn:ietf:params:jmap:core", cap],
         [["CalendarEvent/set",
           {"accountId": account, "destroy": [event_id]}, "d"]])
PY

  log "Stalwart JMAP calendars capability verified"
fi

if [[ "${RUN_MUTATION_PROBE:-0}" == "1" ]]; then
  now_stamp="$(date -u +%Y%m%dT%H%M%SZ)"
  subject="gateway-smoke-${now_stamp}"

  log "Running EWS CreateItem / UpdateItem / DeleteItem mutation probe"
  request_xml \
    "${base}/EWS/Exchange.asmx" \
    "${TMP_DIR}/create.xml" \
    "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><m:CreateItem xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\" SendMeetingInvitations=\"SendToNone\"><m:SavedItemFolderId><t:DistinguishedFolderId Id=\"calendar\"/></m:SavedItemFolderId><m:Items><t:CalendarItem><t:Subject>${subject}</t:Subject><t:Start>2026-03-22T12:00:00Z</t:Start><t:End>2026-03-22T13:00:00Z</t:End><t:IsAllDayEvent>false</t:IsAllDayEvent><t:LegacyFreeBusyStatus>Busy</t:LegacyFreeBusyStatus></t:CalendarItem></m:Items></m:CreateItem></s:Body></s:Envelope>"
  mapfile -t item_bits < <(extract_item_id_and_change_key "${TMP_DIR}/create.xml")
  [[ -n "${item_bits[0]:-}" && -n "${item_bits[1]:-}" ]] || { echo "Failed to extract ItemId/ChangeKey from create response" >&2; exit 1; }
  created_item_id="${item_bits[0]}"
  created_change_key="${item_bits[1]}"

  request_xml \
    "${base}/EWS/Exchange.asmx" \
    "${TMP_DIR}/update.xml" \
    "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><m:UpdateItem xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\" ConflictResolution=\"AutoResolve\" SendMeetingInvitationsOrCancellations=\"SendToNone\"><m:ItemChanges><t:ItemChange><t:ItemId Id=\"${created_item_id}\" ChangeKey=\"${created_change_key}\"/><t:Updates><t:SetItemField><t:FieldURI FieldURI=\"item:Subject\"/><t:CalendarItem><t:Subject>${subject}-updated</t:Subject></t:CalendarItem></t:SetItemField></t:Updates></t:ItemChange></m:ItemChanges></m:UpdateItem></s:Body></s:Envelope>"
  mapfile -t item_bits < <(extract_item_id_and_change_key "${TMP_DIR}/update.xml")
  created_change_key="${item_bits[1]}"

  request_xml \
    "${base}/EWS/Exchange.asmx" \
    "${TMP_DIR}/delete.xml" \
    "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><m:DeleteItem xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\" DeleteType=\"HardDelete\" SendMeetingCancellations=\"SendToNone\"><m:ItemIds><t:ItemId Id=\"${created_item_id}\" ChangeKey=\"${created_change_key}\"/></m:ItemIds></m:DeleteItem></s:Body></s:Envelope>"
  require_contains "${TMP_DIR}/delete.xml" "NoError"
fi

# ---------------------------------------------------------------------------
# AUDIT.MD §37: probe the surfaces the deployment actually depends on, not
# just Autodiscover/FolderSync. Every probe below is read-only unless it sits
# under the RUN_MUTATION_PROBE gate (which sends mail / toggles OOF).
# ---------------------------------------------------------------------------

log "Checking /health/live (process liveness)"
status="$(curl -sS -o "${TMP_DIR}/health-live.json" -w "${HTTP_CODE_FMT}" "${base}/health/live")"
[ "${status}" = "200" ] || { echo "FAIL: /health/live returned HTTP ${status}" >&2; exit 1; }

log "Checking /health/ready (SQLite + auth backend readiness)"
status="$(curl -sS -o "${TMP_DIR}/health-ready.json" -w "${HTTP_CODE_FMT}" "${base}/health/ready")"
[ "${status}" = "200" ] || {
  echo "FAIL: /health/ready returned HTTP ${status}" >&2
  cat "${TMP_DIR}/health-ready.json" >&2
  exit 1
}

log "Checking EAS Sync prime + delta (Calendar collection)"
curl -fsS "${CURL_DEADLINE[@]}" "${auth[@]}" \
  -H 'Content-Type: application/xml; charset=utf-8' \
  --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><Sync xmlns=\"AirSync:\"><Collections><Collection><Class>Calendar</Class><SyncKey>0</SyncKey><CollectionId>1</CollectionId></Collection></Collections></Sync>" \
  "${base}/Microsoft-Server-ActiveSync?Cmd=Sync&User=${GATEWAY_USER}&DeviceId=smoke-device&DeviceType=Outlook" >"${TMP_DIR}/sync-prime.xml"
require_contains "${TMP_DIR}/sync-prime.xml" "${EAS_STATUS_OK}"
prime_key="$(python3 - "${TMP_DIR}/sync-prime.xml" <<'PY'
import re, sys
data = open(sys.argv[1]).read()
m = re.search(r"<SyncKey>([^<]+)</SyncKey>", data)
print(m.group(1) if m else "")
PY
)"
[ -n "${prime_key}" ] || { echo "FAIL: Sync prime returned no SyncKey" >&2; cat "${TMP_DIR}/sync-prime.xml" >&2; exit 1; }
curl -fsS "${CURL_DEADLINE[@]}" "${auth[@]}" \
  -H 'Content-Type: application/xml; charset=utf-8' \
  --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><Sync xmlns=\"AirSync:\"><Collections><Collection><Class>Calendar</Class><SyncKey>${prime_key}</SyncKey><CollectionId>1</CollectionId></Collection></Collections></Sync>" \
  "${base}/Microsoft-Server-ActiveSync?Cmd=Sync&User=${GATEWAY_USER}&DeviceId=smoke-device&DeviceType=Outlook" >"${TMP_DIR}/sync-delta.xml"
require_contains "${TMP_DIR}/sync-delta.xml" "${EAS_STATUS_OK}"

log "Checking EAS ItemOperations Fetch"
# Reuse a ServerId the prime/delta delivered when one is present; an empty
# calendar has nothing to fetch, which is reported as a skip rather than a
# failure.
fetch_id="$(python3 - "${TMP_DIR}/sync-prime.xml" "${TMP_DIR}/sync-delta.xml" <<'PY'
import re, sys
# A ServerId delivered by prime may be DELETED by the delta before this probe
# runs; the gateway then (correctly) answers Fetch Status 6. Pick an Add/Change
# that no Delete supersedes, so the probe exercises a live item.
alive = []
deleted = set()
for path in sys.argv[1:]:
    data = open(path).read()
    for kind, sid in re.findall(r"<(Add|Change|Delete)>\s*<ServerId>([^<]+)</ServerId>", data):
        if kind == "Delete":
            deleted.add(sid)
        else:
            alive.append(sid)
for sid in alive:
    if sid not in deleted:
        print(sid)
        break
PY
)"
if [ -n "${fetch_id}" ]; then
  # [MS-ASCMD] §2.2.3.67.1: `<Store>` is the TEXT `Mailbox` and the address
  # elements are its SIBLINGS (airsync:CollectionId / airsync:ServerId), not a
  # `<Store>` container. The container form only passed because the parser is
  # tolerant; the smoke should exercise the shape real clients send.
  curl -fsS "${CURL_DEADLINE[@]}" "${auth[@]}" \
    -H 'Content-Type: application/xml; charset=utf-8' \
    --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><ItemOperations xmlns=\"ItemOperations:\" xmlns:AirSync=\"AirSync:\"><Fetch><Store>Mailbox</Store><AirSync:CollectionId>1</AirSync:CollectionId><AirSync:ServerId>${fetch_id}</AirSync:ServerId></Fetch></ItemOperations>" \
    "${base}/Microsoft-Server-ActiveSync?Cmd=ItemOperations&User=${GATEWAY_USER}&DeviceId=smoke-device&DeviceType=Outlook" >"${TMP_DIR}/itemoperations.xml"
  # A Fetch only succeeded when its Status is 1 AND the item body was
  # rendered; an error Status with no <Properties> must not pass.
  require_eas_status "${TMP_DIR}/itemoperations.xml" "Fetch" "1"
  require_contains "${TMP_DIR}/itemoperations.xml" "<Properties>"
else
  log "Skipping ItemOperations Fetch: the calendar Sync delivered no ServerId"
fi

log "Checking EWS ResolveNames"
request_xml \
  "${base}/EWS/Exchange.asmx" \
  "${TMP_DIR}/resolvenames.xml" \
  "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><m:ResolveNames xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\" ReturnFullContactData=\"true\"><m:UnresolvedEntry>${GATEWAY_USER}</m:UnresolvedEntry></m:ResolveNames></s:Body></s:Envelope>"
require_contains "${TMP_DIR}/resolvenames.xml" "ResolutionSet"
# A ResolutionSet that is merely PRESENT proves nothing: the gateway answers an
# empty set for a directory miss. Require the address to resolve, and report an
# empty set as a SKIP (directory lookup not configured) instead of a pass.
if grep -q "${GATEWAY_USER}" "${TMP_DIR}/resolvenames.xml"; then
  :
elif grep -q 'TotalItemsInView="0"' "${TMP_DIR}/resolvenames.xml"; then
  log "Skipping the ResolveNames address check: the directory resolved nothing (directory lookup unavailable?)"
else
  echo "FAIL: ResolveNames answered a ResolutionSet without ${GATEWAY_USER}" >&2
  cat "${TMP_DIR}/resolvenames.xml" >&2
  exit 1
fi

log "Checking EWS GetUserOofSettings"
request_xml \
  "${base}/EWS/Exchange.asmx" \
  "${TMP_DIR}/getoof.xml" \
  "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><m:GetUserOofSettingsRequest xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\"><t:Mailbox><t:Address>${GATEWAY_USER}</t:Address></t:Mailbox></m:GetUserOofSettingsRequest></s:Body></s:Envelope>"
require_contains "${TMP_DIR}/getoof.xml" "OofState"

# `GATEWAY_MAPI_ENABLED=0` is a supported EWS/EAS-only deployment: the
# MAPI/HTTP endpoint answers 404 and none of the probes below apply. The
# opt-out must be EXPLICIT — a 404 with MAPI expected is still a failure.
if [[ "${GATEWAY_MAPI_ENABLED:-1}" == "0" ]]; then
  log "SKIP: GATEWAY_MAPI_ENABLED=0 — the MAPI/HTTP probes need that endpoint"
else
log "Checking MAPI/HTTP answers 401 (not a transport error) when unauthenticated"
status="$(curl -sS -o "${TMP_DIR}/mapi-401.txt" -w "${HTTP_CODE_FMT}" \
  -X POST \
  -H 'Content-Type: application/mapi-http' \
  -H 'X-RequestType: Connect' \
  -H 'X-RequestId: 1' \
  -H 'X-ClientInfo: {}' \
  --data-binary 'MAPI' \
  "${base}/mapi/emsmdb/")"
[ "${status}" = "401" ] || { echo "FAIL: unauthenticated MAPI Connect returned HTTP ${status}, expected 401" >&2; cat "${TMP_DIR}/mapi-401.txt" >&2; exit 1; }

log "Checking MAPI/HTTP Connect (session for the streaming probe)"
# A NotificationWait without a session answers immediately, so the streaming
# check below needs a real session: RopLogon (MS-OXCROPS §2.2.3.1.1) as a
# Connect request, whose response carries the MapiContext cookie.
mapi_dn="/o=${GATEWAY_MAPI_ORG:-ExampleOrg}/cn=Recipients/cn=${GATEWAY_USER%%@*}"
python3 - "$mapi_dn" >"${TMP_DIR}/mapi-connect.bin" <<'PY'
import struct
import sys

dn = sys.argv[1].encode() + b"\0"
# RopId(0xFE) LogonId OutputHandleIndex LogonFlags | OpenFlags | StoreState | EssdnSize | Essdn
body = bytes([0xFE, 0x00, 0x00, 0x00])
body += struct.pack("<I", 0)
body += struct.pack("<I", 0)
body += struct.pack("<H", len(dn))
body += dn
sys.stdout.buffer.write(body)
PY
status="$(curl -sS -o "${TMP_DIR}/mapi-connect.out" -D "${TMP_DIR}/mapi-connect.headers" \
  -w "${HTTP_CODE_FMT}" \
  "${auth[@]}" \
  -X POST \
  -H 'Content-Type: application/mapi-http' \
  -H 'X-RequestType: Connect' \
  -H 'X-RequestId: {5C3F7B2A-0000-4000-8000-000000000001}:1' \
  -H 'X-ClientInfo: {}' \
  --data-binary "@${TMP_DIR}/mapi-connect.bin" \
  "${base}/mapi/emsmdb/")"
[ "${status}" = "200" ] || {
  echo "FAIL: MAPI Connect returned HTTP ${status} (is GATEWAY_MAPI_ENABLED=1?)" >&2
  cat "${TMP_DIR}/mapi-connect.out" >&2
  exit 1
}
mapi_cookie="$(python3 - "${TMP_DIR}/mapi-connect.headers" <<'PY'
import sys

for line in open(sys.argv[1]):
    name, _, value = line.partition(":")
    if name.strip().lower() == "set-cookie" and "MapiContext=" in value:
        cookie = value.split("MapiContext=", 1)[1].split(";", 1)[0].strip()
        if cookie:
            print(cookie)
            break
PY
)"
[ -n "${mapi_cookie}" ] || {
  echo "FAIL: MAPI Connect returned no MapiContext cookie" >&2
  cat "${TMP_DIR}/mapi-connect.headers" >&2
  exit 1
}

log "Checking MAPI/HTTP Execute (RopRegisterNotification)"
# This must run BEFORE the NotificationWait probe: without a registered sink
# the poll answers immediately, and the buffering check below would then pass
# on a fully buffered response.
# [MS-OXCMAPIHTTP] §2.2.4.2.2: an Execute response body is the meta-tag block
# followed by the ROP response buffer; §3.2.5.2 lets a server that answers
# immediately forgo the chunked framing, which the gateway does. The ROP is
# RopRegisterNotification (0x29) with NotificationTypes(2)=0 and
# WantWholeStore(1)=1 (MS-OXCROPS §2.2.14.1), which needs no folder handle.
python3 - >"${TMP_DIR}/mapi-execute.bin" <<'PY'
import sys

# RopId(0x29) LogonId(0) InputHandleIndex(0 = logon) OutputHandleIndex(1)
# NotificationTypes(2 LE = 0) WantWholeStore(1 = 1)
sys.stdout.buffer.write(bytes([0x29, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01]))
PY
status="$(curl -sS -o "${TMP_DIR}/mapi-execute.out" -w "${HTTP_CODE_FMT}" \
  "${auth[@]}" \
  -X POST \
  -H 'Content-Type: application/mapi-http' \
  -H 'X-RequestType: Execute' \
  -H 'X-RequestId: {5C3F7B2A-0000-4000-8000-000000000001}:3' \
  -H 'X-ClientInfo: {}' \
  -H 'X-ClientApplication: smoke' \
  -H "Cookie: MapiContext=${mapi_cookie}" \
  --data-binary "@${TMP_DIR}/mapi-execute.bin" \
  "${base}/mapi/emsmdb/")"
[ "${status}" = "200" ] || {
  echo "FAIL: MAPI Execute returned HTTP ${status}" >&2
  cat "${TMP_DIR}/mapi-execute.out" >&2
  exit 1
}
python3 - "${TMP_DIR}/mapi-execute.out" <<'PY' || exit 1
import struct
import sys

body = open(sys.argv[1], "rb").read()
# Two empty meta-tag / additional-header lines, then the ROP response buffer.
rop = body[4:]
if len(rop) < 6:
    print(f"FAIL: Execute response carried no ROP buffer ({body!r})", file=sys.stderr)
    sys.exit(1)
if rop[0] != 0x29:
    print(f"FAIL: expected RopRegisterNotification (0x29), got {rop[0]:#04x}", file=sys.stderr)
    sys.exit(1)
if rop[1] != 0x01:
    print(f"FAIL: expected the echoed output handle 1, got {rop[1]}", file=sys.stderr)
    sys.exit(1)
ret = struct.unpack("<I", rop[2:6])[0]
if ret != 0:
    print(f"FAIL: RopRegisterNotification returned {ret:#010x}", file=sys.stderr)
    sys.exit(1)
PY

log "Checking MAPI/HTTP NotificationWait streams (no Cloudflare 524 buffering)"
# A buffered response would deliver nothing until the poll completes, so on a
# 15 s cutoff the capture would be EMPTY; a chunked response writes PROCESSING
# immediately. Cloudflare answers a buffered poll with 524 after ~100 s.
# The session long-polls for GATEWAY_MAPI_NOTIFICATION_WAIT_SECS (300 s), so
# the curl is expected to still be running when the check ends.
# The poll lasts GATEWAY_MAPI_NOTIFICATION_WAIT_SECS. A budget shorter than the
# observation window below ends the poll on its own, which is NOT a missing
# long-poll: require a budget longer than the window instead of misreporting it.
notification_wait_budget="${GATEWAY_MAPI_NOTIFICATION_WAIT_SECS:-300}"
# ZERO is not "no budget": the gateway reads 0 as "use the default" and still
# long-polls for the server default, so normalise it before the minimum check.
[[ "${notification_wait_budget}" == "0" ]] && notification_wait_budget=300
if ! [[ "${notification_wait_budget}" =~ ^[0-9]+$ ]] || [ "${notification_wait_budget}" -lt 5 ]; then
  log "Skipping the NotificationWait streaming check: GATEWAY_MAPI_NOTIFICATION_WAIT_SECS=${notification_wait_budget} is shorter than the 5 s observation window"
else
  curl -sS -N --max-time 15 -o "${TMP_DIR}/mapi-wait.txt" -D "${TMP_DIR}/mapi-wait.headers" \
    -w "${HTTP_CODE_FMT}" \
    "${auth[@]}" \
    -X POST \
    -H 'Content-Type: application/mapi-http' \
    -H 'X-RequestType: NotificationWait' \
    -H 'X-RequestId: {5C3F7B2A-0000-4000-8000-000000000001}:2' \
    -H 'X-ClientInfo: {}' \
    -H 'X-ClientApplication: smoke' \
    -H "Cookie: MapiContext=${mapi_cookie}" \
    --data-binary 'MAPI' \
    "${base}/mapi/emsmdb/" >"${TMP_DIR}/mapi-wait.code" 2>"${TMP_DIR}/mapi-wait.err" &
  wait_pid=$!
  mapi_wait_pid="${wait_pid}"
  sleep 3
  # Read the CAPTURE before checking liveness: with a short poll budget curl can
  # still be alive at this instant yet already hold the fully buffered response,
  # which carries the leading PROCESSING chunk AND the final DONE. Require a
  # PROCESSING chunk and reject a capture that already reached DONE, THEN assert
  # the request is still pending.
  if ! grep -q 'PROCESSING' "${TMP_DIR}/mapi-wait.txt"; then
    echo "FAIL: NotificationWait did not stream a PROCESSING chunk while pending" >&2
    cat "${TMP_DIR}/mapi-wait.txt" >&2
    exit 1
  fi
  if grep -q 'DONE' "${TMP_DIR}/mapi-wait.txt"; then
    echo "FAIL: NotificationWait already completed before the 15 s observation window (capture held the final DONE marker)" >&2
    cat "${TMP_DIR}/mapi-wait.txt" >&2
    exit 1
  fi
  if ! kill -0 "${wait_pid}" 2>/dev/null; then
    echo "FAIL: NotificationWait returned before the 15 s cutoff (no long-poll)" >&2
    cat "${TMP_DIR}/mapi-wait.txt" >&2
    cat "${TMP_DIR}/mapi-wait.err" >&2
    exit 1
  fi
  if grep -qi '^HTTP/[0-9.]* 524' "${TMP_DIR}/mapi-wait.headers"; then
    echo "FAIL: NotificationWait was buffered to a Cloudflare 524" >&2
    exit 1
  fi
  kill "${wait_pid}" 2>/dev/null || true
  wait "${wait_pid}" 2>/dev/null || true
  mapi_wait_pid=""
fi

# Close the MAPI session explicitly (the EXIT trap repeats this on an early
# failure, and the flag keeps it to a single Disconnect).
mapi_disconnect
fi

if [[ "${RUN_MUTATION_PROBE:-0}" == "1" ]]; then
  log "Checking EAS Settings OOF set/get/disable"
  # Capture the user's current OOF state first; the EXIT trap writes it back.
  # A Get that does not answer Status 1 leaves the restore payload empty, so a
  # mailbox we cannot read is never written to.
  curl -fsS "${CURL_DEADLINE[@]}" "${auth[@]}" \
    -H 'Content-Type: application/xml; charset=utf-8' \
    --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><Settings xmlns=\"Settings:\"><Oof><Get/></Oof></Settings>" \
    "${base}/Microsoft-Server-ActiveSync?Cmd=Settings&User=${GATEWAY_USER}&DeviceId=smoke-device&DeviceType=Outlook" >"${TMP_DIR}/oof-original.xml"
  require_eas_status "${TMP_DIR}/oof-original.xml" "Oof" "1"
  oof_restore_payload="$(oof_payload_from_response_file "${TMP_DIR}/oof-original.xml")"
  [ -n "${oof_restore_payload}" ] || {
    echo "FAIL: the OOF Get returned no <Get> payload to restore from" >&2
    cat "${TMP_DIR}/oof-original.xml" >&2
    exit 1
  }
  # Arm the restores NOW, immediately before the first write. A request that
  # commits but loses its response must still be restored, while a run that
  # never reaches this point must not replay a snapshot over a live mailbox.
  oof_restore_pending=1
  vacation_restore_pending="${vacation_capture_done}"
  sieve_restore_pending="${sieve_capture_done}"
  # The wire shape is [MS-ASCMD] §2.2.1.14.2: one OofMessage per audience, the
  # audience expressed by the AppliesToInternal / AppliesToExternalKnown /
  # AppliesToExternalUnknown EMPTY elements, with Enabled, ReplyMessage and
  # BodyType as siblings inside each OofMessage. The old shape nested
  # BodyType/Body inside AppliesToInternal, which no client sends and the
  # gateway does not read.
  curl -fsS "${CURL_DEADLINE[@]}" "${auth[@]}" \
    -H 'Content-Type: application/xml; charset=utf-8' \
    --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><Settings xmlns=\"Settings:\"><Oof><Set><OofState>1</OofState><OofMessage><AppliesToInternal/><Enabled>1</Enabled><ReplyMessage>gateway smoke OOF</ReplyMessage><BodyType>1</BodyType></OofMessage></Set></Oof></Settings>" \
    "${base}/Microsoft-Server-ActiveSync?Cmd=Settings&User=${GATEWAY_USER}&DeviceId=smoke-device&DeviceType=Outlook" >"${TMP_DIR}/oof-set.xml"
  require_eas_status "${TMP_DIR}/oof-set.xml" "Oof" "1"
  # A Set answers a bare Status; the settings are read back separately.
  if grep -q '<Get>' "${TMP_DIR}/oof-set.xml"; then
    echo "FAIL: an OOF Set must answer a bare <Oof><Status> block, not a Get" >&2
    cat "${TMP_DIR}/oof-set.xml" >&2
    exit 1
  fi
  curl -fsS "${CURL_DEADLINE[@]}" "${auth[@]}" \
    -H 'Content-Type: application/xml; charset=utf-8' \
    --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><Settings xmlns=\"Settings:\"><Oof><Get/></Oof></Settings>" \
    "${base}/Microsoft-Server-ActiveSync?Cmd=Settings&User=${GATEWAY_USER}&DeviceId=smoke-device&DeviceType=Outlook" >"${TMP_DIR}/oof-get.xml"
  require_eas_status "${TMP_DIR}/oof-get.xml" "Oof" "1"
  # A Status 1 with the old reply still stored would mean the Set was silently
  # ignored, so check the round trip, not just the status.
  require_contains "${TMP_DIR}/oof-get.xml" "gateway smoke OOF"
  require_contains "${TMP_DIR}/oof-get.xml" "<OofState>1</OofState>"
  curl -fsS "${CURL_DEADLINE[@]}" "${auth[@]}" \
    -H 'Content-Type: application/xml; charset=utf-8' \
    --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><Settings xmlns=\"Settings:\"><Oof><Set><OofState>0</OofState></Set></Oof></Settings>" \
    "${base}/Microsoft-Server-ActiveSync?Cmd=Settings&User=${GATEWAY_USER}&DeviceId=smoke-device&DeviceType=Outlook" >"${TMP_DIR}/oof-disable.xml"
  require_eas_status "${TMP_DIR}/oof-disable.xml" "Oof" "1"

  log "Checking EAS SendMail (to self)"
  eas_mime_b64="$(python3 - <<'PY'
import base64, os
user = os.environ["GATEWAY_USER"]
msg = (
    f"From: {user}\r\n"
    f"To: {user}\r\n"
    "Subject: gateway-smoke-eas\r\n"
    "MIME-Version: 1.0\r\n"
    "Content-Type: text/plain; charset=utf-8\r\n"
    "\r\n"
    "EAS smoke\r\n"
)
print(base64.b64encode(msg.encode()).decode())
PY
)"
  curl -fsS "${CURL_DEADLINE[@]}" "${auth[@]}" \
    -H 'Content-Type: application/xml; charset=utf-8' \
    --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><SendMail xmlns=\"ComposeMail:\"><ClientId>smoke-eas-${now_stamp}</ClientId><SaveInSentItems/><Mime>${eas_mime_b64}</Mime></SendMail>" \
    "${base}/Microsoft-Server-ActiveSync?Cmd=SendMail&User=${GATEWAY_USER}&DeviceId=smoke-device&DeviceType=Outlook" >"${TMP_DIR}/eas-sendmail.xml"
  require_contains "${TMP_DIR}/eas-sendmail.xml" ">1</Status>"

  log "Checking EWS CreateItem(Message) + SendItem (to self)"
  request_xml \
    "${base}/EWS/Exchange.asmx" \
    "${TMP_DIR}/create-message.xml" \
    "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><m:CreateItem xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\" MessageDisposition=\"SaveOnly\"><m:SavedItemFolderId><t:DistinguishedFolderId Id=\"drafts\"/></m:SavedItemFolderId><m:Items><t:Message><t:Subject>gateway-smoke-mail</t:Subject><t:Body BodyType=\"Text\">gateway smoke</t:Body><t:ToRecipients><t:Mailbox><t:EmailAddress>${GATEWAY_USER}</t:EmailAddress></t:Mailbox></t:ToRecipients></t:Message></m:Items></m:CreateItem></s:Body></s:Envelope>"
  mapfile -t msg_bits < <(extract_item_id_and_change_key "${TMP_DIR}/create-message.xml")
  [ -n "${msg_bits[0]:-}" ] || { echo "FAIL: EWS CreateItem(Message) returned no ItemId" >&2; cat "${TMP_DIR}/create-message.xml" >&2; exit 1; }
  # Record the draft BEFORE sending: if the send never completes, the EXIT trap
  # must know which item this run created.
  smoke_draft_id="${msg_bits[0]}"
  smoke_draft_change_key="${msg_bits[1]:-}"
  send_status="$(curl -sS "${CURL_DEADLINE[@]}" "${auth[@]}" \
    -H 'Content-Type: text/xml; charset=utf-8' \
    -o "${TMP_DIR}/send-item.xml" -w "${HTTP_CODE_FMT}" \
    --data "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><m:SendItem xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\" SaveItemToFolder=\"true\"><m:ItemIds><t:ItemId Id=\"${smoke_draft_id}\" ChangeKey=\"${smoke_draft_change_key}\"/></m:ItemIds></m:SendItem></s:Body></s:Envelope>" \
    "${base}/EWS/Exchange.asmx")" || send_status=""
  if grep -q "NoError" "${TMP_DIR}/send-item.xml" 2>/dev/null; then
    # Sent: the item is (or will be) the Sent copy. Never touch it.
    smoke_draft_id=""
    smoke_draft_change_key=""
  elif [ "${send_status}" = "200" ] && grep -q 'ResponseClass="Error"' "${TMP_DIR}/send-item.xml"; then
    # A definite operation error: the message is still an unsent draft.
    smoke_draft_rejected=1
  fi
  require_contains "${TMP_DIR}/send-item.xml" "NoError"
fi

log "Smoke checks completed successfully"
