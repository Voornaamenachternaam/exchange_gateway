# exchange_gateway

Microsoft Exchange protocol gateway that fronts a Stalwart Mailserver
v1.1.0 backend. **Classic Outlook for Windows Version 2408 Build
16.0.17932.21056 (64-bit)** and **Outlook Android 5.2645.1** are the target
clients. Classic Outlook connects through POX Autodiscover, MAPI/HTTP, EWS,
and NSPI/OAB; Android connects through EAS (WBXML) and mobile Autodiscover.
The gateway translates those client-facing Exchange protocols to JMAP-first
Stalwart APIs, with CalDAV/CardDAV only for verified fallback paths.

> **New Outlook for Windows is not a supported account path for this
> deployment.** Do not substitute it for Classic Outlook: Microsoft limits
> its on-premises Exchange support to IMAP, which cannot satisfy the native
> calendar requirement. See the [supported client matrix](#supported-clients).

Building the container image is out of scope for the operator task. The
published image is pulled from the container registry the operator uses;
the operator only runs the container.

## Supported clients

| Client and version | Supported connection path | Status |
|---|---|---|
| **Classic Outlook for Windows, Version 2408, Build 16.0.17932.21056, 64-bit** | POX Autodiscover → MAPI/HTTP mailbox + NSPI address book + EWS services + OAB | Required Windows target; run the [acceptance matrix](tests/CLASSIC_OUTLOOK_ACCEPTANCE.md) before release |
| **Outlook Android 5.2645.1** | Mobile Autodiscover → EAS 16.1 | Required app target |
| Android system Settings → **Exchange** account | Mobile Autodiscover → direct EAS 16.1 | Required native Android path |
| New Outlook for Windows | Not a supported Stalwart/on-premises Exchange account path | **Unsupported; use Classic Outlook** |
| Older Outlook, Mac, generic IMAP/POP, EAS older than 16.1 | Outside this deployment contract | Not validated or supported |

The [Classic Outlook acceptance checklist](tests/CLASSIC_OUTLOOK_ACCEPTANCE.md)
defines the production evidence required for the Windows path. The
[Cloudflare smoke script](tests/OUTLOOK_CLOUDFLARE_SMOKE.md) verifies protocol
reachability and representative transactions; it is not a substitute for a
real Classic Outlook profile and UI test.

## Deployment

The deployment instructions for this specific use-case live in
[`DEPLOY_RUNBOOK.md`](DEPLOY_RUNBOOK.md). Follow that file to create the
`/armblock/exchange-gateway-data` folder, fill in `docker-compose.yml`
with the required and optional environment variables inline (no `.env`
file is used), and deploy the container with Portainer.

Cloudflare Tunnel and Zero-Trust ingress configuration live in
[`CLOUDFLARED_SETUP.md`](CLOUDFLARED_SETUP.md). That file describes the
routes the operator must configure in the Cloudflare Zero Trust
dashboard and in the existing Stalwart container. No Cloudflare Tunnel
route for the root domain is needed; the root domain's A/AAAA records
already serve other content.

## Backend and authentication context

The gateway is a protocol-translation layer only. It authenticates every
client against the Stalwart backend (JMAP session, or CalDAV where JMAP
is not configured) and finds each mailbox through that same backend; it
holds no credentials of its own and never sends mail directly. Sending
is done JMAP-first (`EmailSubmission/set` with the resolved identity, or
`Blob/upload` + submission for attachment/S-MIME messages), with the
Stalwart SMTP submission service as the fallback: `GATEWAY_SMTP_HOST` is the
bridge-network service name (`stalwart`) and `GATEWAY_SMTP_TLS_SERVER_NAME`
is the PUBLIC MX hostname whose ACME certificate the TLS handshake verifies
(defaults to `GATEWAY_MAIL_HOST`). Setting `GATEWAY_SMTP_HOST` to the public
MX name would break the bridge connection and is not the shipped posture.
