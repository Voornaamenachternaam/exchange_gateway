# Exchange Gateway Full Roadmap

**Roadmap revision:** `b06fe688aaa1b4124a6a930e738e174c7e9789b5`<br>
**Roadmap date:** 2026-12-05<br>
**Backend target:** Stalwart Mailserver v1.1.0<br>
**Rust target:** 1.100.1

Delivered work is recorded in [`ARCHIVE.md`](ARCHIVE.md). This file lists only
what is still outstanding.

## Never crash
People trust a mail server with years of correspondence; a crash loses their work and their trust. **This outranks anything**: never ship a feature through a panic path, and fix a crash before building on top of it.
- **No panics in non-test code:** no `unwrap()`, `expect()`, `panic!`, `unreachable!`, `todo!`, `unimplemented!`; no `unsafe` (`unsafe_code = "forbid"`).
- **Errors are `Result<T, E>`** for example, through the crate's error type and `?`. An unfinished feature returns an error or is disabled; it never panics.
- **Everything from outside is hostile:** for example: message files, server responses, command and MCP/control params, saved mailboxes. `get()` instead of `[i]`, slice strings only at char boundaries, checked/saturating arithmetic, clamp sizes, cap allocations, bound recursion and loops. A mail server or a message can be written by an attacker.
- **Last-resort guard:** `Session::run` turns an escaped panic into an error and restores the mailbox/previous state/etc.; a command that returns an error leaves the mailbox as it was. It's a safety net, not a licence.
- **Tests live in files of their own** (`tests.rs`, `<name>_tests.rs`, `tests/`; `#[cfg(test)] mod <name>_tests;`), never an inline `mod tests {}` in a source file.
- Every crash fix lands with a regression test. One or more (fuzz) test(s) run(s) every command with junkparams; keep it green.
- **Release profile:** `overflow-checks = false`. Do not flip it to `true` (that would create new panic paths); replace the arithmetic sites with `checked_*`/`saturating_*`.

## 1. Verdict

**The requested use-case is not ready for deployment.**

Classic Outlook for Windows Version 2408 Build 16.0.17932.21056 (64-bit) is the
only supported Windows client; New Outlook is explicitly unsupported for this
Stalwart/on-premises Exchange account. The gateway still carries open
synchronization, resource-lifecycle, deployment, and production-acceptance
work (below). A green suite establishes internal consistency, not production
compatibility.

Findings are ordered by priority and grouped by root cause where several
symptoms share one repair. Optional Exchange features that are not required by
the target clients are not listed merely for completeness.

## 2. Resolution conventions

Apply the requested implementation order to every gap:

1. **E — existing dependencies:** reuse code and crates already in the tree.
2. **N — new high-quality dependencies:** add a maintained, fit-for-purpose
   crate only where existing dependencies do not solve the problem.
3. **R — Rust 1.100.1 API:** use the standard library and zero-cost idioms.
4. **C — custom code:** reserve bespoke protocol or infrastructure code for
   what the preceding options cannot provide.

Performance rules (allocation-free hot paths, SIMD/SWAR policy, measurement) are
in `AGENTS.md` → "Performance"; the E/N/R/C letters above remain the canonical,
roadmap-facing form.

JMAP as implemented by Stalwart v1.1.0 remains the preferred backend protocol
wherever it can represent the required behavior. CalDAV remains appropriate
for Tasks/Notes and for explicitly verified fallback cases; CardDAV is a
contacts fallback. A fallback must not silently change object identity or
acknowledge a different outcome from the primary path.

## 3. Outstanding gaps

| # | Priority | Outstanding gap and evidence | Required resolution | Tests to add |
| ---: | --- | --- | --- | --- |
| **14** | **P1 — synchronization scalability** | **Per-user state is not consistently reclaimed.** `ews_delta_locks` entries are intentionally left forever (`src/models.rs:80-87`; insertion at `src/ews.rs:5717-5722`). JMAP `session_cache` and `identity_cache` check TTL but retain stale `DashMap` entries indefinitely (`src/jmap.rs:1649-1689`, `:5706-5744`). | Reuse the same safe lock-guard cleanup pattern as `folder_locks`, or use bounded Moka caches with expiry/capacity (**E**). | High-cardinality user/folder churn tests; inspect entry counts after expiry; concurrent lock-identity and cancellation tests to ensure cleanup never creates a second mutex. |
| **15** | **P1 — deployment connectivity** | **The Compose binding conflicts with the stated cloudflared targets.** Compose publishes only `127.0.0.1:8134:8134` (`docker-compose.yml:319-324`), while the stated routes target port 8134 on the Ubuntu server's **LAN IP**. The runbook instead assumes `http://localhost:8134` (`DEPLOY_RUNBOOK.md:100-110`). | Preferred: change both existing Cloudflare service URLs to `http://localhost:8134`. Alternative: publish to the **specific host LAN IP**, not `0.0.0.0`, and keep the routes on that address. No new hostname or root-domain route is needed. | Docker-level connectivity test through the exact host address cloudflared uses; external HTTPS test for both hosts; assert no wildcard host exposure. |
| **16** | **P1 — production backend qualification** | **Stalwart v1.1.0 is not qualified by the default suite.** The live tests skip without `STALWART_*` credentials, so backend acceptance, version drift, permissions, and real MIME/JSCalendar behavior are unproven in a plain `cargo test`. The supplied Stalwart Compose uses `:latest`. A digest-pinned isolated deployment exists (`.github/workflows/live-stalwart.yml` + `tests/stalwart/bootstrap.sh`), and its restart/outage/recovery phase steps have not yet run on the scheduled job. | Pin Stalwart to the **v1.1.0 digest**, run the isolated live-backend suite with credentials on the target deployment, and gate production approval on it. Test JMAP first; CalDAV/CardDAV only for Tasks/Notes and measured fallback cases. | Live mail/calendar/contact CRUD, recurrence exceptions, attachments, identities, submission, ETag/state changes, >500 objects, permissions, restarts, and fault recovery. |
| **17** | **P1 — deployment defaults do not meet full behavior** | Compose leaves `GATEWAY_ADMIN_USERNAME/PASSWORD` empty (`docker-compose.yml:301-311`), intentionally degrading GAL/NSPI/OAB. `GATEWAY_CALENDAR_CAPABILITY_CHECK=warn` can skip startup verification without those credentials. | Provision a least-privilege Stalwart admin identity for directory JMAP calls, set both values, and require capability verification in preproduction. Use Docker secrets if Portainer supports them in the deployment; inline Compose remains supported where required. | Readiness must fail or clearly block acceptance when required GAL/calendar capabilities are absent; verify only intended directory permissions are granted. |
| **19** | **P1 — settings correctness (open part)** | The default `WorkHours` served when no object is stored is a FIXED, documented value — Monday-Friday 08:00-17:00 with a zero-bias (UTC) time zone and no daylight rule — because the gateway has no user-owned working-hours store to seed a different default from. A client-CONFIGURED block IS persisted (`SetUserConfiguration`/`UpdateUserConfiguration` → `user_config`, served back verbatim), so only the default is fixed. Separately, the master category list is a bounded sample: JMAP exposes no distinct-keyword aggregate, so a category used only by older mail is not listed. | Make the DEFAULT mailbox-owned (a server-side per-user working-hours record). | A test that a stored per-user default is served instead of the fixed block; a documented, tested statement of the category sample window. |
| **21** | **P2 — security/operations surface (open part)** | `/metrics` is UNAUTHENTICATED on its exact route. The shipped `cloudflared/config.yml` denies `^/metrics$` at the public ingress (asserted by `tests/deployment_connectivity.sh`), but loopback-only publishing does not hide it from a tunnel that forwards the path. | Deny `/metrics` at the PUBLIC ingress for every deployment: the shipped tunnel config's `^/metrics$` path rule, or an equivalent path/WAF/Access rule for a dashboard-managed tunnel. | A deployment test that asserts the public ingress denies `/metrics` for the exact route; a separate listener remains future work. |
| **22** | **P2 — build/performance gate (open part)** | The performance gate drives health/Autodiscover, an authenticated EWS `GetServerTimeZones`, and an authenticated MAPI/HTTP `Connect`→`Execute`(`RopGetHierarchyTable`)→`Disconnect` cycle, but the load workers do not drive EAS Ping/Sync (Ping long-polls by design; Sync needs WBXML request synthesis the gate does not do yet). | Extend the load workload with concurrent EAS Ping/Sync, using the live-Stalwart fixture where the protocol needs it. | Comparative benchmarks with retained result tables, latency/throughput/RSS budgets, and concurrent Ping/Sync/MAPI load. |

## 4. Known residuals

Accepted, documented limits on the gateway's behavior. None is a data-loss
regression; each needs the listed follow-up before it can be called solved.

| Residual | Follow-up |
| --- | --- |
| (18a) The OAB content VERSION is unique only WITHIN one gateway process: two instances can mint the same version in the same wall-clock second. The data-file name carries the payload digest and a stale URL is `SnapshotExpired` (503), so no wrong bytes are served, but a multi-replica deployment would need a shared version source. The documented topology is a single gateway instance. | Shared version source if multi-replica is ever supported. |
| (18b) An EWS email delta page is sized before any durable side effect, but a single item set that alone exceeds `GATEWAY_MAX_RESPONSE_BYTES` still requires the operator to raise the ceiling or lower `MaxChangesReturned`; adaptive per-page sizing is future work. A replay cached under an earlier, larger ceiling forces a full resync (`ErrorInvalidSyncStateData`) and is retained for a restored ceiling. | Adaptive per-page sizing. |
| (18c) A NON-item mutation surface that ever starts echoing a full object would need its own response budget; none does today (the EWS item surfaces use `ews::item_mutation_ack`; contact/folder/meeting surfaces echo only ids). | Budget any future full-object ack. |
| (18d) A later collection in the same EAS Sync reply is reserved only its MIN envelope (`SYNC_COLLECTION_MIN_ENVELOPE_BYTES`, 256 bytes), not its ACTUAL rendered size, and the Contacts page is sized without reserving room for later collections: a Contacts page leaving >= 256 bytes followed by a larger collection can still overflow AFTER Contacts committed. | Per-collection byte budgets, or a render-then-commit split, for every collection type. |
| (18e) The EWS contacts sync cursor carries every `(server_id, change_key)` pair and is measured before it is persisted, but the contact SET it describes is re-read from the backend on every call rather than pinned to one snapshot. The cursor is self-describing (a concurrent delete is a `Delete`, an edit an `Update`, a new contact a `Create`), so no change is lost. | A server-side snapshot store if strict pinning is required. |
| (18f) A Tasks/Notes (EAS) page whose FIRST item alone exceeds the ceiling commits nothing and answers Status 6 with the incoming key: that item is undeliverable at this ceiling and the operator must raise `GATEWAY_MAX_RESPONSE_BYTES`. | Adaptive sizing or an operator-facing preflight check. |
| Deferred review findings (pending-subject handle binding, attachment-budget accounting, receive-folder table budget, `CopyToStream` empty-buffer, search-folder `RopOpenMessage`, jmap split unaccounted ids, oversized calendar read recovery, CalDAV GET ETag, IPC first-use seeding race, registration-vs-deletion ordering, `GetBuffer` retry signal, and test-quality items). | Recorded in the PR risk register with rationale. |

## 5. Required Cloudflare changes

1. Change the two existing service URLs to:
   - `calendar.example.com/*` → `http://localhost:8134`
   - `autodiscover.example.com/*` → `http://localhost:8134`

   This matches the Compose loopback publication. Alternatively, retain the
   LAN-IP routes but change the Compose publication to that **specific LAN IP**.

2. No additional route is required for EWS, MAPI, OAB, or ECP; all are served
   on the canonical `calendar` host.

3. Do not create a root-domain tunnel route.

4. Ensure `calendar` and `autodiscover` resolve through the tunnel and are
   proxied. Do not place browser-oriented Cloudflare Access authentication in
   front of native Exchange clients.

5. Keep HTTP on the gateway and TLS termination at Cloudflare, as requested.

6. Deny `^/metrics$` at the public ingress (see gap 21).

Every hostname above follows the repository placeholder convention and must be
replaced only in the operator's own deployment copy.

## 6. Required Stalwart and host changes

1. Replace `stalwartlabs/stalwart:latest` with the **v1.1.0 image pinned by
   digest**; `latest` can silently move to another release.
2. Ensure the HTTP listener provides `/jmap`, `/dav/cal`, and `/dav/card` on
   the shared bridge network.
3. Configure a least-privilege admin identity with the required
   account/mailing-list directory JMAP permissions and populate the gateway
   admin variables.
4. Verify JMAP upload/request/message limits against the gateway's 25 MiB
   attachment policy and SMTP submission TLS certificate for the real MX
   hostname.
5. If Stalwart was upgraded to v1.1.0, follow its release-note requirement to
   add the new passkey permissions to existing default roles—manually or with
   the documented one-time `STALWART_UPDATE_ROLE_PERMISSIONS=true` restart.
   Remove that variable afterward.
6. Prepare the host directory with:
   ```bash
   mkdir -p /armblock/exchange-gateway-data
   chown 10001:10001 /armblock/exchange-gateway-data
   ```
7. In the **operator copy only**, replace the registry image reference, HMAC
   placeholder, domain placeholders, and required credentials. Do not alter the
   repository placeholders or redacted content. No `.env` file exists in the
   Roadmap tree, and none is needed.

## 7. Minimum acceptance gate

Do not treat the gateway as production-ready until:

- Classic Outlook for Windows Version 2408 Build 16.0.17932.21056 (64-bit) is
  the only supported Windows client;
- every P1 gap in §3 is closed and covered by regression tests, and every
  residual in §4 is either closed or explicitly re-accepted;
- Classic Outlook Version 2408 Build 16.0.17932.21056 (64-bit) passes every
  required row in `tests/CLASSIC_OUTLOOK_ACCEPTANCE.md`, including POX account
  setup, MAPI/HTTP cached/online sync, NSPI/OAB, mail/calendar CRUD,
  attachments, send/retry, offline operation, and reconnect without data loss;
- Outlook Android 5.2645.1 and the native Android “Exchange” account flow are
  tested separately;
- the exact Stalwart v1.1.0 container and Cloudflare route shape pass live
  tests;
- repeated restarts, abandoned sessions, backend outages, and large-mailbox
  tests show no lost changes or unbounded resource growth.

## 8. External compatibility references

- [Microsoft: Feature comparison between New Outlook and classic Outlook](https://support.microsoft.com/en-us/outlook/getstarted/feature-comparison-between-new-outlook-and-classic-outlook)
- [Microsoft: Supported accounts in New Outlook for Windows](https://learn.microsoft.com/en-us/microsoft-365-apps/outlook/get-started/supported-account-types)
- [Microsoft: Sync your account in Outlook to the Microsoft Cloud](https://support.microsoft.com/en-us/outlook/getstarted/sync-your-account-in-outlook-to-the-microsoft-cloud)
- [Microsoft: Set up email in Outlook for Android](https://support.microsoft.com/en-us/outlook/install-mobile/set-up-email-in-the-outlook-for-android-app)
- [Microsoft: Add an email account to Classic Outlook](https://support.microsoft.com/en-us/office/add-an-email-account-to-outlook-6e27792a-9267-4aa4-8bb6-c84ef146101b)
- [Microsoft: MAPI over HTTP supportability](https://learn.microsoft.com/en-us/exchange/clients/mapi-over-http/mapi-over-http)
- [Stalwart: JMAP capabilities](https://stalw.art/docs/http/jmap/capabilities)
- [Stalwart: JMAP message and mailbox limits](https://stalw.art/docs/email/settings/jmap)
- [Stalwart: Upgrade guidance](https://stalw.art/docs/install/upgrade)

**Bottom line:** the green suite establishes internal consistency, not
production compatibility. The synchronization, robustness, deployment, and
production-acceptance work above remains before deployment.
