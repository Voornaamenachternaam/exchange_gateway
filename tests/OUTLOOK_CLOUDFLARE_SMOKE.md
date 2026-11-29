# tests/OUTLOOK_CLOUDFLARE_SMOKE.md
# Outlook + Cloudflare + Stalwart smoke harness

This repository now includes a live-environment smoke script for the specific deployment shape targeted by `exchange_gateway`:

- existing **Stalwart Mailserver v1.1.0** with Basic auth,
- **free Cloudflare services** in front,
- Ubuntu Server 24 LTS host,
- `cloudflared` already present on the host,
- native Outlook calendar access through EWS / EAS / Autodiscover.

## Purpose

The script is not a substitute for real Outlook desktop/mobile testing, but it gives the repository a repeatable probe that validates the same externally published gateway surface Outlook depends on:

- ActiveSync `OPTIONS`,
- ActiveSync `FolderSync` bootstrap and invalid `SyncKey` rejection,
- ActiveSync `Sync` prime + delta and `ItemOperations` `Fetch`,
- Autodiscover XML and SOAP,
- Autodiscover JSON,
- EWS `GetFolder`,
- EWS `GetUserAvailability`,
- EWS `ResolveNames` and `GetUserOofSettings`,
- `/health/live` and `/health/ready`,
- MAPI/HTTP unauthenticated `401` and a `NotificationWait` that streams its
  `PROCESSING` chunk immediately (a buffered response would show up as a
  Cloudflare 524),
- optional EAS `Settings` OOF set/get/disable, EAS `SendMail`, and EWS
  `CreateItem`/`SendItem`,
- optional EWS `CreateItem` / `UpdateItem` / `DeleteItem` write-through probe.

## Usage

```bash
export GATEWAY_BASE_URL="https://mail.example.com"
export GATEWAY_USER="user@example.com"
export GATEWAY_PASS="password"
bash tests/outlook_cloudflare_smoke.sh
```

To include the live mutation probe:

```bash
export RUN_MUTATION_PROBE=1
bash tests/outlook_cloudflare_smoke.sh
```

## What the mutation probe verifies

When `RUN_MUTATION_PROBE=1`, the script:

1. creates a calendar item through EWS `CreateItem`,
2. updates that same item through EWS `UpdateItem`,
3. deletes it through EWS `DeleteItem`,
4. toggles EAS OOF on, reads it back through `Settings`, then disables it,
5. sends a message to the authenticated user through EAS `SendMail`,
6. creates a draft message through EWS `CreateItem` and sends it to the
   authenticated user through EWS `SendItem` (so it lands in Sent Items).

That gives a reproducible live smoke check for the Stalwart + Cloudflare + gateway path without requiring Outlook automation or any non-`cloudflared` server connector.
