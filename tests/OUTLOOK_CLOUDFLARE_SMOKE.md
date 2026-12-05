# tests/OUTLOOK_CLOUDFLARE_SMOKE.md
# Outlook + Cloudflare + Stalwart smoke harness

This repository now includes a live-environment smoke script for the specific deployment shape targeted by `exchange_gateway`:

- existing **Stalwart Mailserver v1.1.0** with Basic auth,
- **free Cloudflare services** in front,
- Ubuntu Server 24 LTS host,
- `cloudflared` already present on the host,
- **Classic Outlook for Windows 2408 (16.0.17932.21056, 64-bit)** through
  POX Autodiscover / MAPI/HTTP / EWS / NSPI / OAB;
- Android Exchange accounts and Outlook Android 5.2645.1 through EAS 16.1.

## Purpose

The script is not a substitute for real Classic Outlook desktop or Android
testing. Complete [CLASSIC_OUTLOOK_ACCEPTANCE.md](CLASSIC_OUTLOOK_ACCEPTANCE.md)
before claiming Windows production support. The script provides a repeatable
probe for the externally published protocol surfaces:

- ActiveSync `OPTIONS`,
- ActiveSync `FolderSync` bootstrap and invalid `SyncKey` rejection,
- ActiveSync `Sync` prime + delta and `ItemOperations` `Fetch`,
- Autodiscover XML and SOAP,
- Autodiscover JSON,
- EWS `GetFolder`,
- EWS `GetUserAvailability`,
- EWS `ResolveNames` and `GetUserOofSettings`,
- `/health/live` and `/health/ready`,
- MAPI/HTTP unauthenticated `401`, a real MAPI session (`RopLogon` through a
  `Connect` request, `MapiContext` cookie), and a `NotificationWait` that is
  still pending after 3 s yet has already written its `PROCESSING` chunk — the
  only way that can happen is a chunked, non-buffered response (a buffered one
  would show up as a Cloudflare 524),
- optional EAS `Settings` OOF set/get/disable, EAS `SendMail`, and EWS
  `CreateItem`/`SendItem`,
- optional EWS `CreateItem` / `UpdateItem` / `DeleteItem` write-through probe.

## Usage

```bash
export GATEWAY_BASE_URL="https://calendar.example.com"
export GATEWAY_USER="user@example.com"
read -rsp 'Gateway password: ' GATEWAY_PASS; echo; export GATEWAY_PASS
bash tests/outlook_cloudflare_smoke.sh
```

The MAPI probes build a mailbox DN from `GATEWAY_MAPI_ORG` (default
`ExampleOrg`); set it to the organization configured for the deployment
(`GATEWAY_MAPI_ORG`) if it differs.

### Sieve script restore (REQUIRED for the mutation probe)

Stalwart keeps exactly ONE active Sieve script, and the OOF probe toggles the
managed vacation script: enabling OOF deactivates the user's rules script and
disabling OOF clears the active id. The script therefore captures the active
script before the probe and restores it from its `EXIT` trap. That capture and
restore need direct JMAP access, so set the backend URL and credentials:

```bash
export STALWART_JMAP_URL="http://127.0.0.1:8080/jmap"   # the backend's JMAP base
export STALWART_USER="user@example.com"                 # defaults to GATEWAY_USER
export STALWART_PASS="password"                         # defaults to GATEWAY_PASS
```

Stalwart v1.1.0 serves the session at `/jmap/session`, so include the `/jmap`
suffix. A bare origin (`http://127.0.0.1:8080`) is also accepted: the script
probes `<value>/session` and then `<value>/jmap/session` and uses whichever
answers, so either form works.

Without `STALWART_JMAP_URL` the mutation probe is SKIPPED (the run continues
with the read-only probes): the probe toggles the vacation response and the
active Sieve script, and both are only restorable through JMAP. The gate runs
BEFORE the first write, so a skipped probe leaves the mailbox untouched — the
JMAP calendar write round-trip is gated with it. The snapshots must describe the
mailbox the EAS probes write to, so the probe is also skipped when
`STALWART_USER` differs from `GATEWAY_USER`.

Once the JMAP settings above are exported (they are REQUIRED for the mutation
probe — without them the probe is skipped and the run is read-only), enable the
mutation probe:

```bash
export RUN_MUTATION_PROBE=1
bash tests/outlook_cloudflare_smoke.sh
```

Runs against the same mailbox are serialized by a lock file — but only when
BOTH conditions hold: `flock(1)` is installed (otherwise the script warns and
continues unserialized) AND the overlapping runs share the same lock directory
(`TMPDIR`, default `/tmp`; the lock file name is derived from `GATEWAY_USER`).
Two runs with different `TMPDIR` values use different lock files and can
interleave their captures, so keep `TMPDIR` identical for concurrent runs.

### Retrying a failed restore

A run that cannot restore a snapshot fails and keeps its temporary directory
(the path is printed). Retry ONLY the restore — a fresh run would snapshot the
already-mutated mailbox as its "original" state:

```bash
SMOKE_RESTORE_DIR=/tmp/tmp.XXXXXXXXXX bash tests/outlook_cloudflare_smoke.sh
```

Restore-only mode replays the retained OOF payload, vacation response and
active Sieve id, then removes the directory on success. It needs the same
`GATEWAY_*` / `STALWART_*` settings as the failed run.

## What the mutation probe verifies

When `RUN_MUTATION_PROBE=1`, the script:

0. runs a JMAP `CalendarEvent/set` round-trip (recurring event + per-instance
   exception) against Stalwart when `STALWART_JMAP_URL` is set,
1. creates a calendar item through EWS `CreateItem`,
2. updates that same item through EWS `UpdateItem`,
3. deletes it through EWS `DeleteItem`,
4. captures the current OOF settings and the active Sieve script, toggles EAS
   OOF on, reads it back through `Settings` (requiring the reply text and
   `OofState`), then disables it; an `EXIT` trap restores the captured settings
   (an originally absent reply is cleared explicitly) and re-activates the
   previously active Sieve script even if the run fails,
5. sends a message to the authenticated user through EAS `SendMail`,
6. creates a draft message through EWS `CreateItem` and sends it to the
   authenticated user through EWS `SendItem` (so it lands in Sent Items).

That gives a reproducible live smoke check for the Stalwart + Cloudflare + gateway path without requiring Outlook automation or any non-`cloudflared` server connector.
