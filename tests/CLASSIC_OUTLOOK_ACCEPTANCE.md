# Classic Outlook Production Acceptance Matrix

## Purpose

This is the mandatory Windows acceptance procedure for the gateway's supported
client: **Classic Outlook for Windows, Version 2408, Build
16.0.17932.21056, 64-bit**, on Windows 11.

**New Outlook for Windows is not an accepted substitute.** Its on-premises
Exchange account path does not provide the required native MAPI/HTTP
architecture; IMAP cannot meet the full calendar requirement. Do not mark this
matrix complete using New Outlook, an EAS script, or an Android success.

This matrix verifies the **use-case blocker only**. It does not waive the
independent P0/P1 implementation gaps in the root [`ROADMAP.md`](../docs/ROADMAP.md).
Every applicable row needs observed evidence. `Not run`, a skipped prerequisite,
or a wire-only substitute is not a pass.

## 1. Test identity and evidence

Copy this table into the release evidence and fill every field. Do not put
passwords, bearer tokens, private keys, session cookies, or unredacted mailbox
content in the record.

| Field | Required value/evidence |
| --- | --- |
| Run ID / date (UTC) | _Not recorded_ |
| Tester | _Not recorded_ |
| Windows 11 edition/build/architecture | _Not recorded_ |
| Outlook product | **Classic Outlook for Windows** — screenshot of **File → Office Account → About Outlook** |
| Outlook version/build | **Version 2408, Build 16.0.17932.21056, 64-bit** — exact screenshot/string |
| Outlook profile | New disposable test profile; cached and online modes identified separately |
| Gateway image | Exact immutable tag/digest deployed by Portainer |
| Stalwart image | Exact **v1.1.0** digest; no `latest` |
| Backend contract | Live JMAP session capabilities recorded; CalDAV/CardDAV fallback paths identified |
| Public hosts | Operator's real `calendar.` and `autodiscover.` hosts, never deployed `example.com` placeholders |
| Cloudflare | Both existing dashboard-managed routes reach `http://localhost:8134`, or the deliberately selected specific host LAN IP |
| Gateway configuration | Rendered Compose reviewed without secrets; `GATEWAY_MAPI_ENABLED=1`, `GATEWAY_MAPI_HMA_ENABLED=0` unless HMA is deliberately configured |
| Directory configuration | Least-privilege admin identity configured; full GAL/NSPI/OAB required, not the self-only degraded stub |
| Artifact locations | Redacted Autodiscover response, Connection Status screenshot, request IDs, test results, and relevant logs |
| Overall result | **NOT RUN** until all required rows below have evidence |

Use a disposable mailbox and test counterpart. Back up any pre-existing test
profile. Do not run destructive or migration operations against a production
mailbox. Do not bypass certificate verification or publish test credentials in
CI logs.

## 2. Entry gate

All entry-gate checks must pass before UI acceptance starts.

| ID | Procedure | Pass condition | Evidence / result |
| --- | --- | --- | --- |
| GATE-01 | Verify the exact Outlook build and 64-bit architecture. | Classic Outlook Version 2408 Build 16.0.17932.21056, 64-bit; not New Outlook. | _Not run_ |
| GATE-02 | Confirm `GATEWAY_MAPI_ENABLED=1` and no policy/registry override disables MAPI/HTTP. | `/mapi/emsmdb` and `/mapi/nspi` are advertised and reachable. `MapiHttpDisabled=1` is not set. | _Not run_ |
| GATE-03 | Run `tests/outlook_cloudflare_smoke.sh` against the exact public deployment with a disposable account and its documented backend restore settings. | Script succeeds; any skipped required probe is an entry-gate failure. | _Not run_ |
| GATE-04 | Capture the POX Autodiscover XML using the script's saved response. | Valid Outlook EXCH/EXPR response; MAPI `Type="mapiHttp" Version="1"` attributes; canonical gateway URLs for MAPI, NSPI, EWS, OAB, and ECP; no mobilesync-only substitution. | _Not run_ |
| GATE-05 | Confirm full GAL configuration and `/health/ready`. | Backend is ready; `gal,oab,nspi` are not listed as degraded; readiness does not merely report the self-only stub as full support. | _Not run_ |
| GATE-06 | Check host routing and TLS from the Windows machine; run `tests/deployment_external_probe.sh` (with `GATEWAY_USER`) against the real deployment, and confirm route absence/scope in the Zero Trust dashboard. | Both public hosts resolve to Cloudflare and present trusted certificates; the canonical host forwards the Exchange protocol paths (EAS `OPTIONS` 200, unauthenticated EWS 401), not only `/health*`; the autodiscover host advertises the canonical `https://$GATEWAY_HOST/...` endpoints; `/metrics` is denied on both; no extra root/mail hostname route is needed; an unlisted subdomain does not reach the gateway (no wildcard); HTTP is not exposed on a wildcard host interface. The probe samples paths, so the dashboard (not the probe) is the evidence that no root/wildcard route and no path restriction exists. | _Not run_ |

## 3. Profile creation and protocol selection

| ID | Procedure | Pass condition | Evidence / result |
| --- | --- | --- | --- |
| PROF-01 | In Classic Outlook choose **File → Add Account**, enter the test SMTP address, and use the Exchange account path. Use Control Panel → Mail for an isolated profile if needed. | Profile is created through Outlook POX Autodiscover, not IMAP/POP, EAS, or New Outlook. No repeated password prompt. | _Not run_ |
| PROF-02 | Inspect the saved POX request/response and server logs by request ID. | `/autodiscover/autodiscover.xml` succeeds on the autodiscover host and, where used by the client, on the canonical gateway host. EXCH/EXPR settings match the real mailbox and public host. | _Not run_ |
| PROF-03 | Open Outlook **Connection Status** after the profile settles. | Mailbox transport is **HTTP** (MAPI/HTTP), not RPC/HTTP or IMAP. NSPI/address-book connections also use the gateway. | _Not run_ |
| PROF-04 | Enable **Use Cached Exchange Mode** and allow the initial OST sync to finish. Restart Outlook. | Cached profile reopens without reprovisioning; all selected folders reach a steady synchronized state. | _Not run_ |
| PROF-05 | Repeat PROF-01–PROF-04 with Cached Exchange Mode disabled. | Online mode works independently; no permanent profile fallback to RPC/HTTP or IMAP. | _Not run_ |
| PROF-06 | Run **Test E-Mail AutoConfiguration** with only the test address/password and automatic discovery selected. | POX result succeeds and returns the expected canonical service URLs; no credentials or secrets are retained in evidence. | _Not run_ |

## 4. MAPI/HTTP, NSPI, and OAB

| ID | Procedure | Pass condition | Evidence / result |
| --- | --- | --- | --- |
| MAPI-01 | Capture the real Classic Outlook MAPI `Connect`, `Execute`, and session traffic during initial sync. | Valid `application/mapi-http` exchange; authenticated Connect returns a usable `MapiContext`; subsequent Execute uses the same session. | _Not run_ |
| MAPI-02 | Browse folder hierarchy and open large/small mail folders. | Folder counts and contents match Stalwart; no silently empty or clipped folder after a successful response. | _Not run_ |
| MAPI-03 | Leave the client idle and observe `NotificationWait`; introduce a new message in Stalwart webmail. | Stream emits PENDING keep-alives before Cloudflare timeout, then the new-mail notification arrives without manual Send/Receive or profile restart. | _Not run_ |
| MAPI-04 | Close Outlook and repeat idle/network interruption. | Session is released or expires; server-side notification monitors and EventSource tasks return to baseline; reconnect does not multiply sessions. | _Not run_ |
| NSPI-01 | Use **Check Names** for self, another directory user, and a non-existent address. | Correct directory results and display names; unknown recipient is not falsely resolved to self. | _Not run_ |
| NSPI-02 | Browse/search the GAL and resolve a mailing list. | Results match Stalwart directory, with no empty fallback presented as a successful full GAL. | _Not run_ |
| OAB-01 | Download the Offline Address Book, disconnect/restart, and use cached recipient resolution. | OAB manifest and details download completely; correct ETag/range behavior; cached GAL works offline. | _Not run_ |
| OAB-02 | Repeat OAB download while the directory is unavailable, then restore it. | Retryable failure preserves the last good OAB; a transient outage never replaces it with an empty valid OAB. | _Not run_ |

## 5. Mail, calendar, and supporting services

Run each row in both cached and online mode unless explicitly marked
one-mode-only. Compare the final objects through a second client or direct
read-only JMAP inspection, not just Outlook's immediate UI.

| ID | Procedure | Pass condition | Evidence / result |
| --- | --- | --- | --- |
| MAIL-01 | Send plain text and HTML messages to the test counterpart; receive replies. | Exactly one delivery, correct From/To/Cc/Bcc, one Sent copy, and no duplicate on retry. | _Not run_ |
| MAIL-02 | Compose messages with multiple binary attachments, Unicode names, and an inline image. Download and edit attachments. | Attachment bytes, names, MIME types, and inline relationships survive a complete send/read/edit cycle. | _Not run_ |
| MAIL-03 | Compose and read rich-text content, including formatted text and embedded content. | RTF/body representation remains readable and preserves content; no HTML bytes masquerading as `PR_RTF_COMPRESSED`. | _Not run_ |
| MAIL-04 | Read/unread, flag/unflag, categorize, move, copy, delete, and restore messages. Restart Outlook between operations. | State and folder membership agree in Outlook and Stalwart; no change is silently skipped or replayed. | _Not run_ |
| MAIL-05 | Search the mailbox and use conversation view. | Search scope and results remain correct after restart; no acknowledged-but-empty persistent search criteria. | _Not run_ |
| CAL-01 | Create/edit/delete a single appointment with subject, body, location, time zone, reminder, and attachment. | All fields survive backend read-back and reappear after restart. | _Not run_ |
| CAL-02 | Create a recurring meeting with attendees; edit one occurrence and then the series. Accept/tentative/decline from the counterpart. | Correct exception/master behavior, DST-safe instants, attendee state, iMIP reply, and no duplicate event or reply. | _Not run_ |
| CAL-03 | Create an event in Stalwart webmail while Classic Outlook is running. | Event arrives through the normal notification/sync path without a manual profile reset and survives a later full resync. | _Not run_ |
| EWS-01 | Set/get/clear Out of Office and request free/busy for another account. | Correct persisted OOF and availability responses through EWS; errors are retryable when the backend is unavailable. | _Not run_ |
| EWS-02 | Exercise Classic Outlook settings that use the advertised ECP URL. | Settings pages resolve to the authenticated ECP surface, not a SOAP fault or 404; unsupported settings fail truthfully. | _Not run_ |

## 6. Offline, failure, and restart acceptance

| ID | Procedure | Pass condition | Evidence / result |
| --- | --- | --- | --- |
| LIFE-01 | In cached mode, disconnect the Windows network, read cached mail/OAB, queue a change, then reconnect. | Cached content remains available; the change synchronizes exactly once; no duplicate object or lost update. | _Not run_ |
| LIFE-02 | Suspend/resume Windows and switch networks while sync and NotificationWait are active. | Session recovers within the normal client retry window; no stuck profile or monitor leak. | _Not run_ |
| LIFE-03 | Restart only Stalwart while Outlook is active, then restore it. | Outage is retryable (503 where applicable), not a false empty mailbox/OAB or password-reset loop; cached state remains intact. | _Not run_ |
| LIFE-04 | Restart the gateway container and then Outlook. | Persistent sync cursors, profile, and OST resume correctly; no full data duplication or forced reprovision. | _Not run_ |
| LIFE-05 | Interrupt a send/attachment/calendar write after backend acceptance but before the client response, then retry. | Unknown commit outcome is reconciled idempotently; no false success and no duplicate delivery/object. | _Not run_ |
| LIFE-06 | Run the same account concurrently in Classic Outlook and Android EAS. | Cross-client creates/edits/deletes converge; identities and sync cursors do not suppress one client's changes. | _Not run_ |

## 7. Performance evidence

Measure on the exact production-shaped deployment, with message/attachment and
calendar sizes recorded. Do not substitute a benchmark run on synthetic
handlers for client latency.

| Metric | Required record |
| --- | --- |
| Initial profile and first usable mailbox time | _Not measured_ |
| Cached initial sync duration and item counts | _Not measured_ |
| New-mail notification latency (median, p95, maximum over at least 20 samples) | _Not measured_ |
| Mail/calendar mutation round-trip latency | _Not measured_ |
| Gateway RSS before load, after sync, and after clients disconnect | _Not measured_; must return near a bounded steady-state, not grow per session/OAB request |
| Open JMAP EventSource monitor/task count after Disconnect and idle expiry | _Not measured_; must return to the no-client baseline |
| Cloudflare 524/502/429 count and Outlook password prompts | Must be zero during successful acceptance |

## 8. Release decision

A production sign-off requires:

1. Every required row above marked **PASS** with redacted evidence.
2. Both cached and online Classic Outlook profiles working over MAPI/HTTP.
3. No New Outlook or IMAP profile used as the acceptance result.
4. No unexplained skipped live-backend probes.
5. Independent audit gaps affecting an exercised workflow closed, or an explicit
   release blocker retained. A client-product switch does not fix those gaps.

| Sign-off | Value |
| --- | --- |
| Result | **NOT PRODUCTION-APPROVED until evidence is supplied** |
| Tester/date | _Not recorded_ |
| Blocking AUDIT.md items | See current root audit; independent gaps remain |
| Follow-up run required after gateway/Stalwart upgrade | **Yes — repeat this matrix with the new immutable digests** |

## 9. Official client references

- [Microsoft: Add an email account to Classic Outlook](https://support.microsoft.com/en-us/office/add-an-email-account-to-outlook-6e27792a-9267-4aa4-8bb6-c84ef146101b)
- [Microsoft: MAPI over HTTP supportability and prerequisites](https://learn.microsoft.com/en-us/exchange/clients/mapi-over-http/mapi-over-http)
- [Microsoft: Autodiscover service](https://learn.microsoft.com/en-us/exchange/architecture/client-access/autodiscover)
- [Microsoft: Run New Outlook and Classic Outlook side by side](https://support.microsoft.com/en-us/outlook/getstarted/run-new-outlook-and-classic-outlook-side-by-side)
- [Microsoft: Classic/New Outlook feature comparison](https://support.microsoft.com/en-us/outlook/getstarted/feature-comparison-between-new-outlook-and-classic-outlook)
