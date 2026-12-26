# DEPLOY_RUNBOOK.md — End-to-end runbook for the target use-case

This is the single page that maps the target use-case onto concrete steps:
mailbox domain → DNS → cloudflared → Android "Exchange" account →
**Classic Outlook for Windows Version 2408 Build 16.0.17932.21056 (64-bit)**.
It assumes the gateway image is already published to a registry and Stalwart
Mailserver v1.1.0 is running.

> **Client requirement:** use Classic Outlook, not New Outlook for Windows.
> New Outlook does not support the required native Stalwart/on-premises
> Exchange account architecture. Classic Outlook uses POX Autodiscover,
> MAPI/HTTP, EWS, NSPI, and OAB; it does not use EAS or the mobilesync
> Autodiscover response for its Windows mailbox profile.

> Configuration lives **inline in `docker-compose.yml`**. There is no `.env`
> file. See `CLOUDFLARED_SETUP.md` for the tunnel details; the meaning of every
> variable is documented inline in `docker-compose.yml`.

> **No `.env` file is used in this deployment.** Create
> `/armblock/exchange-gateway-data` on the Docker engine host, place your
> copy of `docker-compose.yml` next to it, and point the gateway service's
> database volume at it. Fill in the missing/required and the optional
> environment variables inline in the compose file; delete any `.env` file
> found in the repository tree. Then deploy the container with Portainer
> (the image is pulled from the registry you use; building the image is
> out of scope — only the `Dockerfile` and `docker-compose.yml` are
> provided here).
>
> **File ownership.** The gateway container runs as user `10001` (see the
> `user:` field in `docker-compose.yml` and the matching `USER` in the
> `Dockerfile`). The folder you created must be writable by that UID —
> run `chown 10001:10001 /armblock/exchange-gateway-data` (or create the
> folder through the container runtime as that user) before first start,
> or the database volume mount will start the container in a crash loop.
> If your Docker volumes live under a different host prefix, use the same
> UID on the host path your compose file mounts.

> **Placeholder convention — read before deploying.** Every `example.com`
> hostname in the deployment templates and docs (`docker-compose.yml`,
> `cloudflared/config.yml`, and these guides) is a **placeholder** and must
> be replaced in your own copy before deployment (the repository templates
> keep the placeholders on purpose and must never be deployed as-is):
>
> | Placeholder | Stands for |
> |---|---|
> | `example.com` | your real root / mail domain — the domain part of your users' email addresses (`GATEWAY_MAIL_DOMAIN`) |
> | `mail.example.com` | your real mailserver hostname / MX record (`GATEWAY_MAIL_HOST`) |
> | `calendar.example.com` | `calendar.` + your real domain — the public EAS/EWS/MAPI host (`GATEWAY_HOST`) |
> | `autodiscover.example.com` | `autodiscover.` + your real domain — the host Android's "Exchange" wizard probes first |
> | `stalwart.example.com` | `stalwart.` + your real domain — the Stalwart web UI host |
>
> After replacement these invariants must hold:
> `GATEWAY_HOST == calendar.<GATEWAY_MAIL_DOMAIN>`,
> Autodiscover host `== autodiscover.<GATEWAY_MAIL_DOMAIN>`, and
> `GATEWAY_MAIL_HOST == <your real MX hostname>` (matching the existing MX
> record). No tunnel route is ever created for the bare root domain — it
> already has A/AAAA records. Only the `calendar.` and `autodiscover.`
> routes to port 8134 are needed. A `.env` file is forbidden in this
> deployment; every value lives inline in `docker-compose.yml`.

---

## 0. Prerequisites

| Item | Value |
|---|---|
| Gateway image | `<registry>/exchange-gateway:0.1.0` (multi-arch: amd64 + arm64) |
| Stalwart | `stalwartlabs/stalwart` pinned to the **v1.1.0** digest |
| Docker network | `my-bridge-network` (external) — shared by Stalwart and the gateway |
| Public Exchange host | `calendar.example.com` *(placeholder for `calendar.<your real domain>`)* → `GATEWAY_HOST`; serves MAPI/HTTP, EWS, NSPI, OAB, Autodiscover, and EAS |
| Windows client | **Classic Outlook Version 2408 Build 16.0.17932.21056, 64-bit**, with MAPI/HTTP enabled (the normal default); New Outlook is unsupported |
| Android clients | **Outlook Android 5.2645.1** plus the Android system **Exchange** account wizard; EAS 16.1 |
| Mail domain | `example.com` *(placeholder for your real root / mail domain)* → `GATEWAY_MAIL_DOMAIN` |
| Mailserver hostname (MX) | `mail.example.com` *(placeholder for your real MX host)* → `GATEWAY_MAIL_HOST` |
| Tunnel | cloudflared on the Ubuntu host, TLS terminated at Cloudflare |

Pin Stalwart in **its** compose (`image: stalwartlabs/stalwart:v1.1.0@sha256:…`)
— `:latest` will silently drift past the version the gateway was validated
against.

---

## 1. DNS records (Cloudflare)

| Name | Type | Content |
|---|---|---|
| `calendar` | CNAME | `<tunnel-uuid>.cfargotunnel.com` (proxied) |
| `autodiscover` | CNAME or A/AAAA | `<tunnel-uuid>.cfargotunnel.com` (proxied) |

Both records must be **Proxied**. A tunnel only routes hostnames that exist
in DNS; `autodiscover` in particular needs the record even though the
dashboard public hostname is configured — otherwise the Android wizard and
Classic Outlook's POX Autodiscover lookup fail.

> **Do not create a record or tunnel route for the bare root domain**
> (`example.com` = your real root domain). It already has A/AAAA records
> and cannot be tunnel-routed; the root-domain Autodiscover fallback is
> not needed because Android's primary probe
> (`autodiscover.example.com`, placeholder for `autodiscover.` + your
> real domain) is served by the `autodiscover` record above.

Android's Exchange wizard and Classic Outlook use
`https://autodiscover.<GATEWAY_MAIL_DOMAIN>/autodiscover/autodiscover.xml`
as an Autodiscover candidate (MS-OXDSCLI §2.2.3), so the `autodiscover`
record is **required**, not optional. Classic Outlook's initial root-domain
POX attempt may fail normally and fall through to this hostname; no
calendar-host route for mail.example.com is required.

---

## 2. cloudflared ingress (dashboard-managed)

The tunnel is configured in the Cloudflare Zero Trust dashboard and the
connector runs with its **token** (`cloudflared tunnel run --token …`).
Under **Networks → Tunnels → your tunnel → Public Hostname**, exactly two
entries point at `http://localhost:8134`:

| Public hostname | Service |
|---|---|
| `calendar.<your domain>` (`GATEWAY_HOST`) | `http://localhost:8134` |
| `autodiscover.<your domain>` | `http://localhost:8134` |

`cloudflared/config.yml` in this repository is an **optional reference for a
locally-managed tunnel** and is ignored by a token-managed connector — do
not render or deploy it for this use case. No root-domain route is created.

---

## 3. Start the gateway

> **Before running the commands below (first start only):** replace the
> `GATEWAY_HMAC_SECRET` placeholder in `docker-compose.yml` with
> `openssl rand -hex 32` output (≥32 chars, must not start with `REPLACE_`)
> — the shipped `REPLACE_…` value fails configuration validation, so the
> container will not start until this is done. While editing the file,
> also replace every `example.com` placeholder hostname (see the
> placeholder convention at the top of this runbook) with your real
> domain / MX hostname.

```bash
# From the directory containing docker-compose.yml
docker compose pull
docker compose up -d
docker compose ps           # expect: healthy
curl -fsS http://localhost:8134/health/ready && echo OK
```

If `health/ready` is not 200, the gateway cannot reach Stalwart's JMAP auth
backend — check `GATEWAY_JMAP_BASE`/`GATEWAY_CALDAV_BASE` and that the two
containers share `my-bridge-network`.

### 3.1 Verify the public Cloudflare path (both hostnames)

`curl` on loopback proves the container is up; it does NOT prove the tunnel
routes both public hostnames. After the tunnel is healthy, run the operator
probe against the real deployment (it uses the system trust store and needs the
public DNS records, and it refuses to run on a curl older than 8.4.0, whose
`--max-filesize` does not bound an unknown-length response):

```bash
GATEWAY_HOST=calendar.<your domain> \
GATEWAY_MAIL_DOMAIN=<your domain> \
GATEWAY_USER=user@<your domain> \
  bash tests/deployment_external_probe.sh
```

It asserts: `https://$GATEWAY_HOST/health/live` is 200; the canonical host
forwards the Exchange PROTOCOL paths (EAS `OPTIONS` answers 200, an
unauthenticated EWS request answers 401 — a route limited to `/health*` answers
404 for both); the autodiscover host returns the Autodiscover document over TLS
and, with `GATEWAY_USER`, advertises exactly
`https://$GATEWAY_HOST/Microsoft-Server-ActiveSync` and
`https://$GATEWAY_HOST/EWS/Exchange.asmx`; `/metrics` is denied (403/404) on
BOTH hostnames; the bare root domain is not routed to the gateway; and an
unlisted subdomain does not reach it either (no wildcard route). A DNS failure,
TLS failure, timeout or refused connection on a negative check FAILS the probe
instead of being read as "not routed": only a completed HTTP exchange, or an
absent DNS record, proves a hostname is unrouted.

The probe samples a few paths, so it cannot prove that a route serves ONLY
those paths. Verify in the Zero Trust dashboard (the target tunnel is
dashboard-managed) or in the active local ingress file that the canonical
hostname's route has no path restriction, that `^/metrics$` is denied on both
hostnames, and that no root or wildcard hostname route exists. The CI gate
`tests/deployment_connectivity.sh` covers the loopback/tunnel-target half and
rejects a path-limited forward and an unexpected hostname pair statically; this
script covers the live public HTTPS half. `--self-test` exercises the probe's
transport-failure classification without a deployment (CI runs it).

---

## 4. Add the account on Android ("Exchange")

1. Settings → Accounts → Add account → **Exchange**.
2. Email: `user@example.com` *(placeholder for your real address)*; choose **Manual setup / Exchange** (not Outlook).
3. Password: the Stalwart password.
4. Server: `calendar.example.com` *(placeholder for `calendar.<your real domain>`)* (the `GATEWAY_HOST`). Accept the
   **device-admin consent** screen: the gateway advertises a policy, but the
   advertised policy is a **no-op** and **no remote wipe is possible**.
5. Choose what to sync: Mail, Calendar, Contacts, Tasks, Notes.

The gateway answers the initial Provision (PolicyKey `0`) with a fresh policy
key and an all-off policy document; Android then proceeds to FolderSync/Sync.

### Tasks and Notes backend (CalDAV)

Stalwart v1.1.0 has no JMAP Task or Note object type, so Tasks and Notes are
backed by CalDAV `VTODO`/`VJOURNAL` objects in two per-user collections
(`/{dav}/cal/{user}/Tasks/` and `.../Notes/`). Each collection is created with
`MKCALENDAR` on the FIRST SYNC OF ITS OWN CLASS: after a Tasks sync only
`/Tasks/` exists, and `/Notes/` appears after the first Notes sync (the reverse
holds too). If the CalDAV backend is unreachable the gateway serves its local
mirror (Sync Status 1) and reconciles once the backend returns. This is an
accepted deviation from the JMAP-first design, not a defect.

Reads and writes behave differently during such an outage, by design:

- **Reads** serve the last mirrored state, so the client keeps working — BUT
  only once the request is AUTHENTICATED. If Stalwart is down and the positive
  authentication caches have expired, the EAS authentication gate answers HTTP
  503 before Sync can read the mirror, so the client cannot use the fallback
  until JMAP (or a cached credential) answers. Mirror reads therefore require
  successful authentication, e.g. while JMAP remains available.
- **Writes to an already-synced Task or Note** (one that has a CalDAV href) are
  REJECTED with Sync Status 6. The edit is not kept locally and is not
  acknowledged as accepted; the client must retry after the backend returns.
  Failing closed keeps the client and Stalwart from diverging.
- **New Task/Note Adds** are REJECTED with Sync Status 6 too: with the backend
  configured but unreachable, recording the add locally would diverge and a
  client retry after recovery would create a duplicate. The client must retry
  once the backend returns.
- **Writes to an item that was never pushed** — only possible for a pre-backend
  (legacy) row that already exists in the local store with no CalDAV href — are
  kept locally, and the next reconciliation ATTEMPTS the upload. The upload is
  not guaranteed on the first successful reconcile: a failed PUT is logged and
  the item stays local, so it can take another sync round before Stalwart holds
  it.
- **Deleting an item that was never pushed** removes its local row and uploads
  nothing: there is no backend object to delete. When the upload's commit is
  certain (the object was never sent, or its PUT clearly failed), recovery does
  not recreate it. The exception is an UNCERTAIN upload: if CalDAV committed the
  PUT but its response was lost, the local row keeps no href, and recovery can
  import that backend object again.

### PolicyKey enforcement (optional)

By default the gateway does **not** enforce the PolicyKey on non-Provision
commands: the advertised policy is a no-op, so refusing a client for a stale key
would only add friction. If a client ever refuses to proceed without an
enforced key, set `GATEWAY_EAS_REQUIRE_POLICY_KEY=1` in `docker-compose.yml`.
The gateway then answers any non-`Provision` command whose `X-MS-PolicyKey` does
not match the stored key with HTTP 200 + global Status 142, which prompts the
client to (re-)provision. `Provision` itself is always allowed so the client can
bootstrap.

---

## 5. Add the account in Classic Outlook for Windows

Use **Classic Outlook Version 2408 Build 16.0.17932.21056 (64-bit)** on
Windows 11. Confirm the build under **File → Office Account → About Outlook**.
If New Outlook opens instead, switch back to Classic Outlook or launch the
Classic executable directly; do not attempt this deployment in New Outlook.

1. In Classic Outlook, choose **File → Add Account** (or use **Control Panel →
   Mail → Email Accounts → New** to create a separate test profile).
2. Enter `user@example.com` *(placeholder for the real mailbox address)* and
   connect using the **Exchange** account path. If the UI offers account types,
   select **Exchange/Office 365**, never IMAP/POP or ActiveSync. Use **Manual
   setup** only if the simplified wizard does not offer the Exchange path.
3. When prompted, enter the Stalwart account password. The shipped gateway
   advertises Basic authentication (`GATEWAY_MAPI_HMA_ENABLED=0`); use an
   app-specific password if that is how the Stalwart account is configured.
4. Classic Outlook performs **POX Outlook Autodiscover**, not mobile EAS
   discovery. Its successful path uses
   `https://autodiscover.example.com/autodiscover/autodiscover.xml` and the
   `/autodiscover/autodiscover.xml` route on
   `https://calendar.example.com` *(both hostnames are placeholders)*. It must
   receive EXCH/EXPR protocol settings including:
   - MAPI/HTTP mailbox: `/mapi/emsmdb`;
   - NSPI address book: `/mapi/nspi`;
   - EWS supporting services: `/EWS/Exchange.asmx`;
   - OAB virtual directory: `/OAB/{b4b87a6e-…}/`.
5. Leave **Use Cached Exchange Mode** enabled for the normal acceptance test
   and complete one run with it disabled as well. Do not disable MAPI/HTTP in
   registry or policy: Microsoft identifies MAPI/HTTP as **HTTP** in the
   **Connection Status** dialog.
6. After profile creation, open **File → Account Settings → Server
   Settings/Connection Status** as applicable and verify the mailbox protocol
   is **HTTP**, not RPC/HTTP or IMAP. Send a message, receive a reply, create
   an event with attendees, and resolve a directory recipient before calling
   the profile working.
7. Record the exact build and every result in
   [`tests/CLASSIC_OUTLOOK_ACCEPTANCE.md`](tests/CLASSIC_OUTLOOK_ACCEPTANCE.md).
   A successful `curl` or EAS sync is not proof that Classic Outlook works.

### Explicitly unsupported Windows path

**New Outlook for Windows must not be used for this account.** Microsoft
limits its on-premises Exchange account support to IMAP and does not provide
the required native MAPI/HTTP account architecture. IMAP cannot meet the full
native calendar requirement. Switching to Classic Outlook is mandatory.

### Android remains a separate EAS path

Outlook Android 5.2645.1 and Android Settings' **Exchange** account wizard use
mobile Autodiscover and EAS 16.1. Their `mobilesync` response points to
`https://calendar.example.com/Microsoft-Server-ActiveSync` *(placeholder)*.
Do not infer Classic Outlook compatibility from an Android success, or Android
compatibility from a Classic Outlook success.

---

## 6. Verify

```bash
# Local end-to-end smoke (Autodiscover + OPTIONS + a Ping), from the repo.
# The script takes no positional arguments; it reads GATEWAY_BASE_URL /
# GATEWAY_USER / GATEWAY_PASS from the shell environment and refuses to
# run against a placeholder hostname. example.com below is a placeholder
# for your real domain.
export GATEWAY_BASE_URL='https://calendar.example.com'
export GATEWAY_USER='user@example.com'
read -rsp 'Gateway password: ' GATEWAY_PASS; echo
export GATEWAY_PASS
tests/outlook_cloudflare_smoke.sh
```

For Classic Outlook, also run every required row in
[`tests/CLASSIC_OUTLOOK_ACCEPTANCE.md`](tests/CLASSIC_OUTLOOK_ACCEPTANCE.md):
POX profile creation, MAPI/HTTP `Connect`/`Execute`, cached and online modes,
NSPI/OAB, mail and calendar CRUD, attachments, offline resume, and reconnect.
The smoke script checks representative wire paths but cannot drive the Outlook
UI. For Android, confirm send/receive, event/contact/task/note changes, and
Ping delivery separately. Production acceptance requires evidence for both
platforms; do not mark unexecuted client tests as passed.

---

## 7. Troubleshooting

| Symptom | Likely cause | Check |
|---|---|---|
| Android wizard: "couldn't connect" | Autodiscover DNS/ingress missing or placeholder hostnames | `curl -fsS https://autodiscover.example.com/autodiscover/autodiscover.xml` *(placeholder for `autodiscover.<your real domain>`)* |
| Mail arrives late / battery drain | Ping cut by Cloudflare (HTTP 524) | ensure `GATEWAY_MAX_PING_HEARTBEAT=80`; look for 524 in `docker compose logs` |
| Random 429s, sync stalls | rate limiter too small for one egress IP | raise `GATEWAY_RATE_LIMIT_REQUESTS_PER_MINUTE` |
| 503 with `Retry-After` | Stalwart backend unreachable | `docker compose ps`, `curl http://stalwart:8080/jmap/.well-known/jmap` from the gateway net |
| Calendar events lost on create | JMAP calendar write discarded by backend | the write path self-verifies and auto-disables JMAP writes on a discard; look for "stored an empty event; disabling JMAP calendar writes" in the log, then confirm `GATEWAY_CALENDAR_CAPABILITY_CHECK` findings in the startup log |
| `health/ready` flapping | readiness mirrors the JMAP arbiter | pin Stalwart version; verify JMAP up |
| Gateway unhealthy after a Stalwart restart | expected: readiness requires the backend | wait for Stalwart to return; do not restart the gateway manually (stock Compose never restarts an unhealthy container) |
| Outlook re-prompts for password | backend outage answered as 401 (must not happen) | confirm the gateway returns 503, not 401, during a Stalwart outage |

## 8. Rollback

```bash
docker compose down
# redeploy the previous pinned image tag
docker compose up -d
```
