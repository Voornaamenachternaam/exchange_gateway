# DEPLOY_RUNBOOK.md — End-to-end runbook for the target use-case

This is the single page that maps the target use-case onto concrete steps:
mailbox domain → DNS → cloudflared → Android "Exchange" account → New Outlook
for Windows. It assumes the gateway image is already published to a registry
and Stalwart Mailserver v1.1.0 is running.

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
| Public EAS host | `calendar.example.com` *(placeholder for `calendar.<your real domain>`)* → `GATEWAY_HOST` |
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
dashboard public hostname is configured — otherwise the Android wizard's
first probe resolves nowhere.

> **Do not create a record or tunnel route for the bare root domain**
> (`example.com` = your real root domain). It already has A/AAAA records
> and cannot be tunnel-routed; the root-domain Autodiscover fallback is
> not needed because Android's primary probe
> (`autodiscover.example.com`, placeholder for `autodiscover.` + your
> real domain) is served by the `autodiscover` record above.

Android's Exchange wizard probes
`https://autodiscover.<GATEWAY_MAIL_DOMAIN>/autodiscover/autodiscover.xml`
first (MS-OXDSCLI §2.2.3), so the `autodiscover` record is **required**, not
optional.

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

## 5. Add the account in New Outlook for Windows

1. Add account → enter `user@example.com` *(placeholder for your real address)*.
2. New Outlook discovers the service via Autodiscover
   (`https://autodiscover.example.com/autodiscover/autodiscover.json/v1.0/…`
   *(placeholder for `autodiscover.<your real domain>`)* and the XML/`.svc`
   endpoints). The gateway serves the `mobilesync` response pointing at
   `https://calendar.example.com/Microsoft-Server-ActiveSync` *(placeholder
   for `calendar.<your real domain>`)*.
3. **Microsoft cloud sync path:** for a non-Microsoft (Stalwart) account, New
   Outlook and Outlook Android may sync through Microsoft's cloud sync service
   rather than directly from the device. The credentials you enter transit that
   service. If this is unacceptable, use an account/flow that syncs directly.
   This is a property of the clients, not the gateway.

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

Then confirm in each client: send/receive mail, create/move an event, add a
contact, create a task and a note, and check that a change made in Stalwart
webmail shows up (push via Ping) within ~one heartbeat.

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
